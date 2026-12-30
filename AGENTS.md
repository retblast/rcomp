# rcomp repository instructions

rcomp is the Vulkan-only Wayland compositor for the R-suite. The shared R-suite
rules live in `retblast/meniscus` on `main`. For HTML mocks, reuse the shared
kit in `../meniscus/docs/mocks/kit/` (see `../meniscus/docs/mocks/kit/README.md`)
instead of rebuilding control styles from scratch. Local rules below extend or
override the shared guide for `rcomp`.

<!-- rsuite-agent-layers:start -->
## Agent knowledge layers

**Mandatory Turn-1 read (before your first reply, plan, or edit):** In any
R-suite repository, read these files from `retblast/meniscus` `main` (use
`../meniscus` when it is on `main`; otherwise fetch from raw GitHub `main`):

1. `AGENTS.md` (shared R-suite guide) and `agents/README.md` (topic index).
2. `agents/design-principles.md`, `agents/project-goals.md`, and
   `agents/empirical-research.md`.
3. The role and topic notes from `agents/README.md` that match the current task.

Do not answer, triage, plan, or edit until you have read those files. If a
shared file is unreachable, report the exact failure and stop rather than
guessing rules from memory. Re-read a shared file mid-session when `main` moves
or the task changes topic.

Layer order (a later layer adds local rules and overrides an earlier layer only
where it says so): (1) shared `retblast/meniscus` `AGENTS.md`, (2) shared
`agents/*.md`, (3) this repo's `AGENTS.md`, (4) this repo's `agents/*.md`,
(5) `PLAN.md`, `STATUS.md`, `docs/`, and ADRs.

Source URLs when `../meniscus` is absent or not on `main`:
`https://raw.githubusercontent.com/retblast/meniscus/main/AGENTS.md` and
`https://raw.githubusercontent.com/retblast/meniscus/main/agents/<name>.md`.
Do not use a feature-branch or vendored copy, and do not copy shared text into
another repository. To add shared knowledge, add a flat `agents/*.md` file and
list it in `agents/README.md`. Keep guidance tool- and model-agnostic.
<!-- rsuite-agent-layers:end -->

## Project — rcomp

Read [PLAN.md](PLAN.md). Keep the renderer Vulkan-only. Test nested sessions on
a disposable Wayland display. Never take the active seat during tests. Keep
shell policy in rshell and shared visual tokens in Meniscus. Use rterm as an
integration client. Keep all three repositories read-only unless requested.

Run `nix-shell --run scripts/check` before committing. It runs formatting,
strict clippy, locked tests, and the build. Run both native smoke tests in
PLAN.md after changes to input, rendering or protocols. Check buffer lifetimes,
output scale, idle wakeups and client disconnects. Measure copies and frame
timing before reporting a performance improvement.

## Local overrides

- Follow the shared rust10x rules for new Rust code. Keep main and module roots
  focused on wiring. Separate domain logic, protocol handlers and backend code.
  Use typed errors with readable messages. Prefer fallible operations and
  propagate failures. Use a narrow lint expectation with a reason only for a
  proven invariant. Name tests `test_<module>_<operation>_<case>` and keep
  fixtures local.
- Keep commits atomic. Set the development version in `Cargo.toml` and update
  `Cargo.lock` with it. Review compatibility of the CLI, IPC, configuration and
  desktop behavior at each release. Version a release once across its commits.
  Reserve `0.5.0` for the full standalone acceptance gate in PLAN.md.
- Include the behavior change, tests, remaining risks and dependency order in
  PR descriptions. Review each diff against its declared base and test the
  combined stack. Recheck the base, head and CI after each landing.
