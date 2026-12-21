# rcomp repository instructions

This repository inherits the shared R-suite engineering guide in `../meniscus/AGENTS.md` (Rust, Nix, PR stack review, SemVer/release checks, HTML-mock-first, and verification rules). For HTML mocks, reuse the shared kit in `../meniscus/docs/mocks/kit/` (see `../meniscus/docs/mocks/kit/README.md`) instead of rebuilding control styles from scratch. The snapshot below should be kept trimmed to `rcomp`-specific entry points and overrides as the codebase grows.

## Start with evidence

- Read the nearest project instructions and the current plan. Run
  `git rev-parse --show-toplevel`, `git status --short --branch`,
  `git rev-parse HEAD` and `git worktree list`. Inspect both staged and unstaged
  changes. Preserve concurrent work. Compare a running binary with its source
  revision before drawing conclusions.
- Trace the input, state transition and visible result. Find the closest test.
  Define an observable acceptance check for each requested behavior.
- Separate investigation from implementation. Change only the requested
  repositories. Keep reference applications read-only unless explicitly in scope.
- If work is split, give each contributor exclusive paths. One integrator owns
  shared interfaces, lockfiles and release metadata. Review the combined diff.

## Design and behavior

### HTML reference before implementation

- Before changing a visible surface or interaction, build or update a local HTML
  mock. Name the source revision, fixtures, viewport, scale, fonts and states.
  Review the mock before writing native UI code. Preserve it as the target.
- Require 1:1 correspondence. Give controls stable IDs in both implementations.
  Capture the browser and compiled app with the same inputs and frame timing.
  Compare measured bounds, text, roles, states, colours, shadows and pixels.
  Use an opt-in native dump of actual layout and state. A dump alone cannot
  prove the final composited image. Never substitute the mock for native output.
- Fail on missing controls or unexpected differences. Save the diff and report
  any unresolved mismatch. Do not relax thresholds, silently update a golden
  image or claim parity from a visual estimate. Keep private data out of dumps.

### Shared behavior

- Inherit the user’s interface (system UI or sans), serif, monospace and emoji
  families. The shell owns suite preferences. Keep app-specific font settings
  scoped to content where users need them, such as documents or code. Record
  resolved fonts in visual checks.

- Use the shared design language and HIG. Check which rules are adopted.
  Reuse a shared control before adding another. Keep a visual constant in its
  owning token or component definition. Keep domain logic in the application.
- Separate focus, selection, activation, pending, disabled and failure states.
  Give interactive elements accessible names, roles and values. Test keyboard
  and pointer activation, dismissal, focus restoration and repeated input.
- Preserve layout and hit targets through animation. Keep pressure local to
  the active child. Respect reduced motion, high contrast and reduced transparency.
  Check body text at 4.5:1 and meaningful marks at 3:1 over supported backdrops.
- Show actionable errors and keep technical details in diagnostics. Do not log
  secrets, clipboard data, terminal contents or user documents.

## Implementation

- Use small Rust modules with explicit ownership and narrow public APIs.
  Keep module roots for wiring. Use typed errors and propagate failures.
  Avoid unchecked panic paths. Explain narrow lint exceptions at their source.
- Keep blocking file, process, bus and compositor work off the UI thread.
  Bound queues and retries. Handle cancellation, stale replies, lost services
  and shutdown. Notify the view after state changes. Do not repaint at idle.
- Separate saved values from effective settings. Respect read-only policy.
  Never edit generated files in place. Validate before replacing live state.
  Test startup without a provider, reconnect, invalid input and recovery.
- Keep builds reproducible. Pin dependencies and review lockfile changes.
  Avoid absolute checkout paths. Use the project development shell. Do not
  activate a host configuration or change system services during verification.

## Verification and handoff

- Run a focused regression first, then formatting, strict lint, locked tests
  and the project build. Check exit status and nonzero test counts. A skipped
  test or an empty filter provides no evidence.
- Isolate displays, session buses, sockets, home and configuration. Use a
  disposable compositor for native input and screenshots. Never drive a live
  desktop. Browser mocks are references. Verify the native result separately.
  Compare narrow and wide layouts and integer and fractional scale factors.
- Review the actual staged diff for unrelated edits, credentials, personal data
  and scratch files. Keep each commit independently buildable and focused.
  Follow the project's release policy. Push or publish only on explicit request.
- Update the plan after each verified milestone. Record evidence, gaps and next
  steps. On handoff include branch, HEAD, changed paths and active jobs. Poll
  existing jobs before starting another. Distinguish local, pushed, released
  and running versions.

## Project — rcomp

Read [PLAN.md](PLAN.md). Keep the renderer Vulkan-only. Test nested sessions
on a disposable Wayland display. Never take the active seat during tests.
Keep shell policy in rshell and shared visual tokens in Meniscus. Use rterm
as an integration client. Keep all three repositories read-only unless requested.

Run `nix-shell --run 'cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked && cargo build --locked'`.
Check buffer lifetimes, output scale, idle wakeups and client disconnects.
Measure copies and frame timing before reporting a performance improvement.

### Rust and review

Follow the [rust10x base guides](https://github.com/rust10x/rust10x/tree/main/pack/guide/base)
for new Rust code. Keep main and module roots focused on wiring. Separate
domain logic, protocol handlers and backend code. Use typed errors with
readable messages. Prefer fallible operations and propagate failures.
Use a narrow lint expectation with a reason only for a proven invariant.
Name tests `test_<module>_<operation>_<case>` and keep fixtures local.

Run `nix-shell --run scripts/check` before committing. Run both native
smoke tests in PLAN.md after changes to input, rendering or protocols.
Include the behavior change, tests, remaining risks and dependency order
in PR descriptions. Review each diff against its declared base and test
the combined stack. Recheck the base, head and CI after each landing.

Keep commits atomic. Set the development version in Cargo.toml and update
Cargo.lock with it. Review compatibility of the CLI, IPC, configuration
and desktop behavior at each release. Version a release once across its
commits. Reserve 0.5.0 for the full standalone acceptance gate in PLAN.md.
