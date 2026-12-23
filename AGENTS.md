# rcomp repository instructions

rcomp is the Vulkan-only Wayland compositor for the R-suite. The shared R-suite
rules live in `retblast/meniscus` on `main`. For HTML mocks, reuse the shared
kit in `../meniscus/docs/mocks/kit/` (see `../meniscus/docs/mocks/kit/README.md`)
instead of rebuilding control styles from scratch. Local rules below extend or
override the shared guide for `rcomp`.

<!-- rsuite-agent-layers:start -->
## Agent knowledge layers

This guide is one layer of the R-suite instructions. Load the layers in this
order. A later layer adds local rules and overrides an earlier layer only where
it says so.

1. **Shared R-suite guide** — `retblast/meniscus` `AGENTS.md` on `main`. It
   applies to Meniscus and every R-suite application.
2. **Shared topic notes** — `retblast/meniscus` `agents/*.md` on `main`. Read
   `agents/README.md` for the index, then load the notes for the current task.
3. **Repository guide** — `AGENTS.md` in the current repository. It holds entry
   points, local rules, and overrides.
4. **Repository topic notes** — `agents/*.md` in the current repository. Read
   `agents/README.md` for the index, then load the notes for the current task.
5. **Project documents** — `PLAN.md`, `STATUS.md`, `docs/`, and ADRs remain
   canonical for their subjects.

Read shared layers from the `main` branch of `retblast/meniscus`. Use a sibling
checkout at `../meniscus` when it is on `main`. Otherwise read the file from
GitHub `main`:
`https://raw.githubusercontent.com/retblast/meniscus/main/AGENTS.md` and
`https://raw.githubusercontent.com/retblast/meniscus/main/agents/<name>.md`.
Do not use a feature-branch copy or a vendored copy, and do not copy shared
text into another repository.

Shared files can change during a session when `main` moves. Re-read a shared
file when the task touches its topic. Reloading mid-session is safe and
expected.

To add knowledge, put a Markdown file in `agents/` and list it in
`agents/README.md`. Keep the guidance agnostic to the coding tool and model.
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
