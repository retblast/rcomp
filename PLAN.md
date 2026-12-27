# rcomp Architecture and Roadmap

Status: nested single-window prototype and experimental standalone multi-output KMS backend. Phase 5 includes opt-in Vulkan backdrop blur. The v0.5 target is a full workday on the standalone desktop.

## 1. Goal

Build a standalone Wayland compositor for the R-suite (`rshell`, `rterm`, and `meniscus`) that:

- Uses **Smithay** (pure Rust) for Wayland protocol plumbing, DRM/KMS, `libinput`, and session management.
- Uses **Vulkan only** (no OpenGL/EGL) so it shares WGSL shaders and visual behavior with `retblast/gpui` and `meniscus`.
- Keeps **`rshell` as a separate process** connected over standard Wayland protocols plus one typed IPC socket.
- Treats **fractional scaling** as a first-class invariant from day one.
- Builds natively the workspace-strip and event behaviors currently maintained as patches on Hyprland.

## 2. Core Stack Decisions

| Area | Choice | Reason |
| --- | --- | --- |
| Compositor base | Smithay (Rust) | Same language, safety model, and Cargo/Nix workflow as `rshell` and `meniscus`. Handles `xdg-shell`, `wlr-layer-shell`, `dmabuf`, `libinput`, DRM/KMS, `screencopy`, and fractional scale. |
| GPU & shaders | `ash` (DRM/KMS + `dmabuf` interop) + `wgpu` locked to `Backends::VULKAN` | Zero OpenGL dependency. Lets `rcomp` share WGSL shaders (`projective.wgsl`, masked blur, `radial_light`, `ProjectiveOp`) with `retblast/gpui`. Keep rendering behind a trait so hot passes can drop directly to `ash`. |
| Shell process | Separate `rshell` process | A UI panic or reload does not crash the compositor or close user apps. |
| Compositor IPC | Typed Unix-domain socket (JSON or bincode) behind a trait in `rshell` | Lets `rshell` support `HyprlandBackend` and `RcompBackend` side by side during migration. |
| Display scales | Logical layout coords, physical render/damage coords | Target profiles: `2560x1600 @ 5/3x` (166.7%) and `1920x1200 @ 4/3x` (133.3%). |

### Why Smithay

- **Library, not a framework:** `rcomp` owns the event loop, scene graph, layout engine, workspace strip, IPC, and render passes. Smithay supplies the Wayland and Linux plumbing (`xdg-shell`, `wlr-layer-shell`, `dmabuf`, DRM/KMS, `libinput`, seat, clipboard/DnD, `screencopy`, fractional scale).
- **Pure Rust over `wlroots` C FFI:** Avoids `unsafe` bindings and C ABI churn across Nixpkgs updates while sharing the same Cargo and Nix build graph as `rshell`, `rterm`, and `meniscus`.
- **Battle-tested in daily drivers:** Production compositors such as `cosmic-comp` and `niri` use Smithay, so multi-monitor hotplug, explicit sync, and fractional scaling edge cases are actively exercised.
- **Honest tradeoff:** Smithay's built-in Vulkan renderer is less turnkey than its GLES2 renderer, and its API moves quickly. That fits `rcomp` because Meniscus requires custom Vulkan/`wgpu` shaders anyway: use Smithay for protocols, input, DRM/KMS, and `VulkanAllocator`/`dmabuf`, and own the render passes.

## 3. High-Level Architecture

```mermaid
flowchart TD
    HW["Hardware and OS\nDRM/KMS outputs, libinput, seatd/logind"]
    CORE["rcomp (Smithay core)\nWayland protocols, layout and focus engine,\nscene graph, damage tracker, Vulkan renderer"]
    APPS["Client apps\nrterm and standard Wayland apps\n(xdg-shell, XWayland)"]
    SHELL["rshell (retblast/gpui)\nbar, menus, notifications,\nlauncher, lock screen UI"]

    HW --> CORE
    CORE -- "Wayland protocols" --> APPS
    CORE -- "wlr-layer-shell, ext-session-lock,\nforeign-toplevel, screencopy" --> SHELL
    CORE <-- "Typed native IPC socket" --> SHELL
```

`rcomp` owns outputs, input, scene compositing, and window layout. `rshell` remains a separate GPU-accelerated shell client.

## 4. Vulkan Frame Pipeline (Meniscus Effects)

No OpenGL or EGL is linked anywhere in `rcomp`.

```mermaid
flowchart TD
    BUF["Client buffers\n(dmabuf + DRM modifiers, explicit sync)"]
    PASS1["1. Opaque and base layer pass\nunderlays, wallpaper, tiled windows (damaged rects)"]
    PASS2["2. Dual-Kawase blur pyramid pass\noffscreen half/quarter-res VkImages\n(only damaged regions behind glass/frost)"]
    PASS3["3. Meniscus surface and projective pass (WGSL)\nrounded clip mask, blur sample, saturation boost,\ntilt homography, pointer-reactive specular rim"]
    PASS4["4. DRM/KMS scanout\n(direct scanout bypass for fullscreen apps)"]
    DISP["Display output\n5/3x 2560x1600, 4/3x 1920x1200"]

    BUF --> PASS1
    PASS1 --> PASS2
    PASS2 --> PASS3
    PASS3 --> PASS4
    PASS1 -. "fullscreen bypass" .-> PASS4
    PASS4 --> DISP
```

Every Meniscus effect runs in one Vulkan frame graph. Fullscreen apps bypass blur and projective passes completely via direct scanout.

### Vulkan Invariants

1. **Scoped blur damage:** Expand damage rects by the blur kernel radius and update only that tile of the blur pyramid. Skip pass 2 when no glass/frost surface overlaps damage.
2. **Direct scanout:** Bypass compositing straight to KMS planes for fullscreen `xdg_toplevel` surfaces and `gamescope`.
3. **Explicit sync and modifiers:** Use `linux-drm-syncobj-v1` and `zwp_linux_dmabuf_v1` modifier negotiation through Smithay's `VulkanAllocator` to avoid implicit-fence stalls.
4. **Degraded fallbacks in the same pass:** Expose `reduced_transparency` (skip blur, use solid Meniscus fallback tints) and `reduced_motion` (identity tilt/homography) as uniform flags. Layout geometry and hit targets must not shift.
5. **No OpenGL dependency:** Use Smithay `backend_vulkan`, `backend_drm`, and `backend_winit` (Vulkan surface), with `wgpu` locked to `Backends::VULKAN`.

## 5. Current NixOS Baseline Requirements

Observed from the host NixOS configuration (snapshot at planning time):

- **R-suite overlays:** `rshell` (`7f4cf1687c3ff0f316845dcd265f69b776d65d8d`) and `rterm` (`e32c64efd401d52877bf8d9caa0ebab2087dce13`).
- **Custom Hyprland behaviors and patches to replace natively:**
  - `0001-strip-repair-render-selection-layout-preparation-and.patch`: a transactional Strip manager owning gesture render offset, alpha, forced rendering, and prepared layouts (with separate tiled/floating work area origins), mutation gating by transaction generation so cancelled gestures cannot strand state, switch animations starting from the dragged offset, and fullscreen isolation on foreign outputs.
  - `0002-lua-publish-workspace-id-changes.patch`: emits `workspace.id_changed` (`old_id`, `new_id`) on compaction so per-workspace records (float-mode marker, dock map, fullscreen origin) stay in sync. In `rcomp`, key those records by a stable workspace handle and emit renumber events explicitly.
  - `hyprland.lua` policies: per-monitor scales (`4/3x` laptop, `5/3x` on `desc:CRT HDMI` with 10-bit HDR and SDR luminance 203, `1x` fallback), `special:gaming` workspace that prefers `desc:CRT HDMI` (falling back on unplug and moving back on hotplug), per-workspace tiled (`dwindle`) / floating toggle, and `es,us` keyboard layout switching.
- **Session plumbing:** `withUWSM = false` (Home Manager owns the systemd user target), `xdg-desktop-portal-gtk`, `gnome-keyring`, `gvfs`, `upower`, `power-profiles-daemon`, `colord`, `dconf`, PAM service for screen lock, and fontconfig subpixel `rgba = "none"` / `lcdfilter = "none"`.
- **Shell integration:** launches `rshell`, binds `SUPER + Space` to `rshell launcher`, emits `rshell:workspace-drag:begin` and `rshell:workspace-drag:end`.
- **Companion services/tools:** `polkit` agent, idle locking (lock at 300s, DPMS off at 600s, no auto-suspend), fingerprint auth at lock screen (patched `libfprint` for `elanspi 04f3:3212`), `gammastep` (`6500:4000`), `grim`, `slurp`, `wl-clipboard`, `playerctl`, `pamixer`, `brightnessctl`, `libnotify`, `blueman`.

## 6. Phased Roadmap

| Phase | Scope | Acceptance Gate |
| --- | --- | --- |
| **0. Repo and spec** | Cargo workspace, Nix devShell, IPC schema, layout rules, keybind config format. | Builds cleanly in Nix; IPC protocol types compile in a shared crate or schema. |
| **1. Nested window bootstrap** | Smithay `winit` Vulkan backend running inside the current compositor; `xdg-shell` commit, keyboard/pointer focus, damage tracking. | `rterm` launches, accepts input, resizes, and closes inside the nested `rcomp` window. |
| **2. TTY / DRM-KMS backend** | Real outputs, `libinput`, `seatd`/`logind`, VT switching, multi-monitor layout, hotplug, fractional scales (`4/3x`, `5/3x`). | Runs standalone on a spare TTY with crisp rendering on both target displays. |
| **3. Layout and workspace engine** | Workspaces, tiling/floating rules, workspace strip swipe, focus history, fullscreen, move/resize, keybinds. | Daily-usable window management with deterministic unit tests on layout geometry. |
| **4. Shell protocols and IPC** | `wlr-layer-shell`, `ext-session-lock`, `screencopy`, `foreign-toplevel-management`, clipboard/DnD, and `rcomp` IPC wired to `rshell`. | `rshell` bar, system menu, notifications, launcher, and lock screen work without Hyprland. |
| **5. Meniscus Vulkan pass** | Dual-Kawase blur pyramid, rounded clip masks, specular rims, projective tilt, spring animations, reduced-motion/transparency fallbacks. | Solid 60/120 Hz under damage tracking, zero idle repaints, verified text contrast. |
| **6. Daily-driver polish** | XWayland (as needed), idle/DPMS, `xdg-desktop-portal`, crash recovery, NixOS module. | Runs a full workday without losing windows or falling back to Hyprland. |

### v0.5.0 Meniscus surface tags, global cursor light, and optics

Required for v0.5.0 so `rshell`, `rterm`, and future Meniscus apps share one
compositor-managed material and lighting pass instead of hand-rolling blur:

- **Surface role tags (`meniscus_core::theme::SurfaceTag`):** Consume stable
  wire tags (`none`, `glass`, `frost`, `dark-frost`, `paper`) attached to
  menus, popovers, toolbars, and windows. Apply Kawase blur and frosting in
  the compositor pass for blur-enabled roles (`glass`, `frost`, `dark-frost`)
  and skip blur for `none` and `paper`.
- Standalone layers, popups and windows accept `ext-background-effect-v1`.
  Explicit Meniscus tags take priority. Each committed region uses one blur
  pyramid. Skip masks above 512 operations or rectangles. The material VM
  probe matched `tests/material.html#region` at scale 200 with zero differing
  pixels. Destroying the effect restored the original frame. The evolving
  shell layout still needs separate verification.
- **Optics parameters (`meniscus_core::theme::SurfaceOptics`):** Apply
  single-pass SDF bevel edge refraction (`refraction_px`) and subtle
  per-channel RGB chromatic fringe (`chromatic_fringe`) only in a thin bevel
  band along rounded rims, keeping centers sharp and undistorted. Default
  targets from `meniscus-core`: `glass` (`18 px`, `0.28`), `frost`/`dark-frost`
  (`6 px`, `0.12`), `paper`/`none` (`0`, `0`). Gate both off under
  `reduced_transparency` and `power_saver`.
- **Global cursor light:** Publish one compositor-owned cursor-light position
  across all windows so optically clear toolbar pebbles (transparent at rest,
  no dark hover box) catch the rim seamlessly across app boundaries without
  static per-window glints.
- **Liquid indicators:** Support subtle edge refraction along the leading
  meniscus crest of liquid sliders and loading bars when optics are enabled.

### v0.5.0 installation and login gate

Before tagging v0.5.0, verify the installed session on a clean NixOS VM.
Run it as a regular user without a checkout, development shell, or manual
device paths.

- Ship an RComp package, a NixOS module, and a Wayland session entry for
  the display manager. Document installation, TTY startup, and rollback
  for NixOS and the runtime requirements for other Linux distributions.
- Provide the Vulkan loader and access to the host GPU driver, seat, input
  devices, and keyboard data. Discover the session's DRM device at startup.
  Set up the user session environment, D-Bus, and desktop portals.
- Include RShell and RTerm in the default desktop profile. Start RShell
  once after the display is ready. Verify its native RComp adapter with
  live workspace changes in both directions. Open RTerm with Super+Return
  and launch an application from RShell.
- Verify locking, unlock, logout, and a second login. Check that session
  processes exit on logout. Keep Hyprland selectable during migration.

The installed session must also pass the full-workday test on hardware.

Both installed login tests passed on 0.2.0-dev.87 with the local RShell
adapter and packaged RTerm. The TTY and SDDM guests verified that the
session bus reports the RComp PID as the owner of `org.meniscus.Appearance1`.
A user overlay enabled high contrast and advanced the snapshot generation.
The snapshot survived an RShell crash unchanged. On the second login the
new RComp process loaded high contrast at generation 1. This checks the
provider lifecycle. App rendering with the upstream subscribers remains open.

### Development shell

On x86_64 Linux, review `.envrc` and run `direnv allow` once per checkout.
The direnv shell hook loads the pinned flake on entry. With nix-direnv,
the cached environment lives in `.direnv/`. Changes to `shell.nix` also
invalidate that cache. Run `scripts/check` inside the shell or use
`direnv exec . scripts/check` from a noninteractive shell. Cargo keeps its
incremental development artifacts in `target/`. Both `nix develop` and
`nix-shell` use the same shell definition.

### Build and verify the Nix package

Run `nix build --no-link` for the pinned release package on x86_64 Linux.
Run `nix-build --no-out-link` to use the package set on the Nix search path.
The package reads its version from Cargo.toml and vendors crates from
Cargo.lock. To select a pinned package set, use
`import ./default.nix { inherit pkgs; }` in the caller's Nix expression.

Run `scripts/test-package` on NixOS. It runs the package in a temporary
directory under headless Weston with a clean environment and software Vulkan.
Set `RCOMP_SOFTWARE_ICD` to override the default x86-64 Lavapipe manifest.
The smoke test checks idle presentation, client rendering and disconnect.
For the standalone VM, build the probe with `nix-shell --run scripts/check`
and run the following command from the checkout.

```sh
RCOMP_BINARY="$(nix-build --no-out-link)/bin/rcomp" RCOMP_TEST_LOCK=1 scripts/test-kms
```

The VM supplies its own driver and seat. The installed login session and
hardware acceptance checks remain separate.

### NixOS session module

For a test configuration, add this repository as a flake input named
`rcomp`. Pass the flake inputs to the NixOS modules with `specialArgs`.
With RShell and RTerm as separate flake inputs, use the following module.

```nix
{ inputs, pkgs, ... }:
let
  system = pkgs.stdenv.hostPlatform.system;
in {
  imports = [ inputs.rcomp.nixosModules.default ];
  programs.rcomp = {
    enable = true;
    shellPackage = inputs.rshell.packages.${system}.default;
    terminalPackage = inputs.rterm.packages.${system}.default;
  };
}
```

If overlays already supply `pkgs.rshell` and `pkgs.rterm`, omit the two
package overrides. The module adds a Wayland session to an existing display
manager. It leaves the default session unchanged. It also provides
`rcomp-session` for a separate test TTY. Set `programs.rcomp.drmDevice` to
an explicit card path when the primary GPU does not drive the display.

Keep the previous session installed. To roll back, select it at login and
disable `programs.rcomp.enable` in the next configuration. The module enables
graphics, polkit, GTK and wlroots portals. After the first output is ready,
the startup helper publishes the Wayland socket, desktop and session type
to D-Bus and the user service manager. It starts the RComp graphical
session target and requests the wlroots backend before starting RShell.
The launcher stops the session target on exit.
The login test checks the activation environment, the Screenshot interface
and the wlroots ScreenCast interface on both logins. Add `--arg screencast true`
to the login test to capture a monitor through the public ScreenCast portal
and PipeWire on each login. The module sets Slurp as the default monitor
chooser for the shared wlroots portal. Explicit NixOS chooser settings take
precedence. Escape must cancel selection without a stream. The guest then
requests a new session and clicks the monitor to approve capture.
The guest requests separate streams for native PipeWire and GStreamer.
Each probe checks the dimensions and skips one startup sample. It then
requires at least 30 valid frames over six seconds.
Every frame must show three exact RGB samples from the test window and a
fourth sample from a changing marker. A delivery gap or a stale marker
longer than one second fails the test. The window color changes on relogin.

The default GStreamer pipeline stalled after one sample. The source trace
showed a corrupt buffer with timestamp zero and valid frames timestamped
against the guest monotonic clock. The corrupt buffer could arrive second.
The test client uses the system clock with base time zero. It drops flagged
corrupt buffers only in the first two positions and fails on later corruption.
It reads BGRx samples directly and releases each sample before waiting again.

At 1280×800 with software Vulkan and the local shell adapter, GStreamer
delivered 66 and 67 checked frames on TTY and 67 on each SDDM login.
The longest delivery gap was 123 ms. Native PipeWire delivered 65–67
frames per login. These are guest measurements. The client workaround
does not establish compatibility with default GStreamer pipelines.
Long recordings and hardware capture still need verification.

Run `nix-build --no-out-link tests/session.nix` for the module test. It
evaluates NixOS with SDDM, validates the generated desktop entries and
executes the launchers against test programs with an isolated PATH. It checks
automatic selection and an explicit card path that contains a space.

Run the installed TTY login test on a Linux builder with KVM. Supply the
two desktop packages from the configuration under test. With both overlays
in the default package set, run `nix-build --no-out-link tests/login.nix`.
For explicit package paths, use the following command with Nix store
directories in `RSHELL_PACKAGE` and `RTERM_PACKAGE`.

```sh
nix-build --no-out-link tests/login.nix \
  --arg shellPackage "builtins.storePath \"$RSHELL_PACKAGE\"" \
  --arg terminalPackage "builtins.storePath \"$RTERM_PACKAGE\""
```

The VM signs in a regular user on tty1 and runs the registered desktop
entry. It checks automatic DRM selection on seat0, one RShell instance,
bar reservation, Super+Return, the focused RTerm window and Super+Q.
The guest has no checkout or development shell. This passed on virtio-gpu
with software Vulkan, a locally packaged RShell adapter and a Wayland-capable
RTerm build. Another RTerm 0.1.0 package started a process without mapping
a window. Check the exact package with `scripts/test-terminal "$RTERM_PACKAGE/bin/rterm"`
before the VM run. The guest opens the RShell launcher, searches for rterm
and activates its installed desktop entry. It checks that the new window
has a different ID. The guest kills RShell and requires a new shell PID,
a working command socket and a restored bar. The terminal PID, focused
window and session generation must survive. Ctrl+Alt+Right then switches
to another workspace and hides the terminal.
Clicking the first RShell workspace button must restore the original
workspace and the same focused window. The guest then logs out over IPC
and signs in again on tty1. It checks that the previous RComp, RShell
and RTerm processes exit. The new session must have a fresh generation,
a bar, no application windows and a working command socket. It must
reject the previous generation's logout request.

Add `--arg sddm true` to the same command to run the display-manager
test. It uses an X11 greeter and the registered RComp Wayland session.
The driver waits for the visible SDDM greeter, signs in with a VM-only
account and checks the Wayland session type with logind. After logout it
waits for the greeter again and repeats authentication. Both the TTY and
SDDM tests passed with the local RShell adapter and packaged RTerm.
The SDDM test does not exercise a Wayland greeter or a hardware GPU.

## 7. Traps to Avoid

- Do not write GPU blur shaders before Phase 5. Prove nested rendering, DRM/KMS, and IPC with flat surfaces first.
- Profile damage tracking early so animated `rshell` menus never trigger full-screen repaints.
- Keep Phases 1–4 in nested mode or on a spare TTY/VM. Never debug input grabs on an active desktop session.

## 8. Nested prototype

Run these checks from the repository root with a Vulkan-capable Wayland driver.
The second smoke test uses a local build of the sibling terminal.

```sh
nix-shell --run 'cargo build --locked && scripts/smoke'
nix-shell --run 'scripts/test-relay'
nix-shell --run scripts/test-terminal
nix-shell --run scripts/test-clipboard
```

The terminal input test uses a separate private Smithay socket and software Vulkan.
It sends key events through the seat, checks the text and terminal dimensions
inside the PTY, and verifies pointer entry, buttons, scrolling, touchpad stops
and departure in the client protocol trace before a clean close. It bypasses
host key translation. It also starts a separate `wl-copy` process, checks
that keyboard focus returns to the terminal, sends Ctrl+Shift+V and verifies
the pasted UTF-8 text in the PTY.

The clipboard and primary selection follow keyboard focus while unlocked.
Lock surfaces receive keyboard input without either selection offer.
RComp passes transfer descriptors between clients and keeps no history. Background
selection access through `ext-data-control-v1` (used by RShell) and
`wlr-data-control` is off by default. Set `RCOMP_CLIPBOARD_CLIENTS` before
launch to a colon-separated list of absolute executable paths that should
get both protocols. Only include programs trusted to read and replace both
selections without focus. RComp resolves the paths at startup and checks
the socket peer's executable at connection time. This filter cannot isolate
hostile processes running as the same user.

The clipboard test uses a private nested session. It grants background access
only to `wl-paste`, uses ordinary focused selection requests from `wl-copy`,
and checks Unicode, binary data, replacement, owner exit and primary selection
independence. The host clipboard is outside the test session.

The harness creates a private runtime directory and a headless Weston Vulkan
display. It checks for idle presentations, a client frame and a clear after
disconnect. The terminal check requires at least ten DMA-BUF submissions and
rejects any CPU pixel upload reported by the renderer. These checks do not
measure display latency, verify pixels or prove direct scanout.

- The nested backend polls the display, listener and host event loop together.
  It has no periodic render timer. Set `RCOMP_FRAME_STATS=1` to log CPU
  submission time and upload bytes. Submission time includes acquisition.
- The relay sends compatible DMA-BUFs to a host subsurface. It forwards the
  release event after the host releases the buffer. It clips damage on
  untransformed unit-scale frames. Shared memory still uses a full upload.
- Test only trusted clients. There is one visible top-level. Popups, transformed
  surfaces, shell layers, fractional output policy and multi-window composition
  still need implementation. Verify keyboard, pointer and resize end to end.
- Next, test native Vulkan image import with explicit synchronization and
  a fallback for unsupported modifiers. Compare CPU time, stalled frames and
  upload bytes across identical workloads. Evaluate io_uring only for measured
  I/O bottlenecks. Keep the idle loop free of periodic wakeups.
- Match rshell's action IDs, session generations and workspace events when
  defining IPC. Keep workspace identity stable across renumbering. Read shared
  effect policy from Meniscus before adding render passes.

[Aizome's benchmark](https://github.com/bitemyapp/sekka/blob/3d14ce6a7d9c53c6e39be3e98ca6c958c0e8770b/desktop/aizome/crates/aizome-comp/examples/frame_bench.rs)
and [nested backend](https://github.com/bitemyapp/sekka/blob/3d14ce6a7d9c53c6e39be3e98ca6c958c0e8770b/desktop/aizome/crates/aizome-comp-core/src/backend/winit.rs)
are references for isolated load tests and damage tracking.

## 9. Standalone display bring-up

Build the compositor and test client with `nix-shell --run scripts/check`, then run
`scripts/test-kms` on an x86_64 NixOS host with KVM, QEMU and Mesa Lavapipe.
The test boots an isolated kernel and initramfs with a virtio GPU. It passes
no host card, disks or input devices to the guest. It uses a real shared-memory
Wayland client and checks QEMU screen captures before and after client exit.
The guest must report two completed page flips. The runner removes the guest
root and initramfs on exit. It keeps logs and captures in `target/kms.*` on
failure. Set `RCOMP_KEEP_KMS=1` to keep them after a successful run too.

Use `rcomp --drm auto [--rshell]` in a disposable VM. After libseat activates
the session, Smithay selects the seat's boot VGA device or its first DRM
card. This selects one GPU. It does not combine connectors on multiple GPUs.
Use `--drm DEVICE` to override selection and repeat `--input EVENT_DEVICE`
to limit input devices. Without overrides, libinput monitors the active seat.

Run `RCOMP_TEST_AUTO_DRM=1 scripts/test-kms` to verify the selected card
and seat before virtual connector hotplug. The session manager grants access to
DRM and input devices through libseat. The backend assigns distinct compatible
display controllers to connected outputs. Each uses its preferred mode, two
XRGB staging buffers and an independent page flip queue. A flip completes the
callbacks for that output. The Vulkan staging path reads back pixels and copies
rows into the display buffer. It prioritizes compatibility during bring-up.

Standalone clients can request `wp_presentation` feedback. Each output
keeps the submitted feedback until its page flip completes. A cancelled
flip discards its feedback. The clock is `CLOCK_MONOTONIC`. RComp uses
the DRM event timestamp when the driver reports a monotonic timestamp
and supplies a nonzero value. Otherwise it samples the clock at completion.
The fixed refresh interval comes from the pixel clock and scan totals.
RComp extends the 32-bit DRM sequence across wrap on each active head.
Only direct scanout sets the zero-copy flag.

The standard KMS probe requires `PRESENTATION_OK`. It checks the clock,
output event, increasing timestamps, refresh interval, two direct and two
staged frames, and discarded feedback on a destroyed surface. Virtio reports
zero for its sequence. Hardware timestamp accuracy and variable refresh
remain unverified.

The standalone backend advertises linear XRGB8888 and ARGB8888 DMA-BUFs. Version 4
feedback reports the device number of the open KMS card so clients can
find the corresponding render node. Version 3 clients still receive the
format and modifier. RComp accepts a single readable plane at offset zero.
An untransformed unit-scale XRGB buffer
that covers the output goes through DRM PRIME and a KMS page flip. RComp
keeps the previous framebuffer and client buffer until the next flip
completes. This path uses implicit synchronization. Smaller buffers and
rejected direct flips use a synchronized CPU copy and Vulkan staging.

The VM's `scanout_probe` exports two full-size XRGB buffers, a full-size
ARGB buffer and a smaller XRGB buffer.
It checks release events after each presentation. The harness checks both
direct flips, the transition to staging and every pixel in all four captures.
This test uses virtio GPU buffers. It does not measure physical GPU latency
or establish support for tiled modifiers or explicit fences.

Standalone outputs use 160/120 on eDP-1, 200/120 on a display whose EDID
identifies it as CRT HDMI and 120/120 otherwise. The physical mode stays
unchanged. XDG toplevel sizes and pointer positions use logical coordinates.
RComp publishes the preferred scale through `wp_fractional_scale_v1` and
uses `wp_viewporter` to map a source rectangle to its destination. A native
buffer can still scan out directly when the mapping preserves each pixel.
The Vulkan staging path filters cropped or resized content.

KMS gives the CRT HDMI profile priority when assigning controllers and
ordering outputs. A scale override does not change the profile. Run
`RCOMP_SCALE_120=160 RCOMP_TEST_OUTPUT_ORDER=1 scripts/test-kms` to put
200/120 on the second virtual display. The VM checked its logical origin
at x=960, size of 614 × 461, cursor hotspot, workspace moves and reconnect.
The gaming workspace uses the first routed output. When CRT HDMI leaves,
the first remaining output takes over. Reconnecting CRT HDMI restores
priority. The ordinary workspace stays underneath. The gaming ID survives
strip compaction and appears after the numbered workspaces in IPC with
`"special":"gaming"` after first use. The first strip step hides gaming.
Numbered shortcuts select the regular strip. Swipe previews pause while
gaming is visible.

Run `RCOMP_TEST_GAMING=1 scripts/test-kms` to check window identity, focus,
workspace selection, fallback and return. Seven VM captures matched
`tests/gaming.html` with zero differing pixels at 200/120 and 160/120.
The VM uses virtual connectors. The physical CRT HDMI test remains open.

Run `RCOMP_SCALE_120=160 scripts/test-kms` for the laptop fraction. Repeat
with 200 (the test default) and 120. The test overrides connector detection
in the guest. It checks the preferred scale, logical configure size, native
scanout and the bounds of a cropped image with a contrasting border.
The compositor accepts an override from 120 to 480 in units of 1/120.

With no explicit input paths, libinput watches the udev seat reported by
libseat. Supplying one or more `--input` paths selects
only those devices and disables automatic discovery. Touchpad settings
apply on each device addition.

The seat advertises an XKB `es,us` keymap. The standalone backend starts
both DaKai keyboard interfaces in US English and other keyboards in Spanish.
Super+K swaps both preferences. A key press selects the group for its source
device before the client receives the key. The nested backend sees a single
host keyboard and starts in Spanish. The terminal test checks the resulting
text in a real PTY. The VM checks that the group changes and the shortcut's
K press and release stay out of the client event stream.

The guest runs udev with the input classification rule. It sends keystrokes,
motion, clicks and wheel events through a USB keyboard and a virtio mouse.
It removes the keyboard, waits for the removal event, plugs in a replacement,
and checks that the same Wayland client receives its key press and release.

Standalone sessions expose `zwp_relative_pointer_manager_v1`. RComp sends
accelerated motion in logical coordinates before clipping at the output
edge. It preserves libinput's unaccelerated deltas and microsecond timestamp.
Absolute devices and scene refreshes do not generate relative events.
The lock VM checks that no relative motion reaches the application during
lock. After unlock it checks all 15 movements toward the top left corner
and one return movement.

Standalone sessions also expose `zwp_pointer_constraints_v1`. A surface
needs both keyboard and pointer focus to capture the pointer. A lock
freezes the cursor while relative motion continues. Confinement keeps
motion inside the surface and the requested region. RComp releases capture
on keyboard focus loss, desktop lock or a compositor drag. It keeps the
last cursor position on release and ignores optional position hints.

The lock VM requests a persistent pointer lock before the window maps.
It checks that a 12 × 8 mouse movement sends relative motion without an
absolute update. Switching to an empty workspace releases the pointer.
The hidden client must receive neither absolute nor relative motion.
On return, the pointer enters at the new position and the same constraint
activates again. A 13 × 9 movement must send only relative motion.
Locking the desktop releases capture again. After desktop unlock the
client requests one-shot confinement to 64 × 64 logical pixels. The test
checks both coordinates at the lower right edge and requires release on
the next desktop lock.

The VM uses seatd on VT1. Ctrl+Alt+F1 through F12 request a session change
from the standalone backend. The test switches to VT2, sends a key while
inactive and returns via the guest console. It verifies that the client
missed the inactive key, received the next key, and retained identical pixels
after resume. The nested backend leaves VT control to the host.

The standalone backend listens for DRM changes through udev and probes the
card again on session resume. Outputs form a horizontal row in logical
coordinates, with the external 5/3 display first and the laptop on the right.
New windows fill empty outputs first. Further windows share a tiled output.
Each window retains its workspace when another window covers it or a display
disconnects. Returning displays show the next workspaces in strip order.
The current implementation rebuilds all scanout buffers on topology changes.
With no connected display at startup it publishes an 800×600 logical output.
On disconnect it keeps the last logical size and client image, releases both
scanout buffers and waits for a display. It does not run a frame timer while
disconnected. The VM forces the virtual connector off at startup and again
with a client mapped. It sends synthetic DRM change events and compares the
restored screen capture with the original.

The VM also enables a second connector with a 1024×768 mode at 4/3 scale.
It checks the output origin and client configure size, captures both displays,
moves the pointer both ways and checks keyboard focus. It then removes
the second display and compares the images after reconnection.
For these tests, comma-separated `RCOMP_SCALE_120` values select scales by
one-based DRM interface number. A single value applies to all connectors.

Physical seat access, logind, physical cable hotplug, Vulkan DMA-BUF image
import and HDR remain open.

## 10. Application shortcuts

Super+Return and F12 start a separate Ptyxis instance. Set `RCOMP_TERMINAL`
to an executable name or path to select another terminal. The launcher
passes RComp's own Wayland socket and runs the executable directly. Use an
executable wrapper if the terminal needs arguments. Super+Q requests a
graceful close from the focused toplevel. Super+F toggles the XDG fullscreen
state. A fullscreen tile takes the whole output until it returns to the split.

The following bindings apply in standalone sessions.

| Keys | Action |
| --- | --- |
| Alt+Tab | Cycle through windows on the focused workspace, then focus another visible output if there are no other windows on this workspace. |
| Ctrl+Alt+Left or Right | Slide the whole workspace strip by one position. |
| Ctrl+Alt+Shift+Left or Right | Move the focused window to the adjacent workspace and follow it. |
| Super+G | Show or hide the gaming workspace on the preferred output. |
| Super+Shift+G | Move the focused window into gaming or back to the ordinary workspace underneath it. |
| Super+1 through Super+0 | Align workspace 1 through 10 with the focused output, within the strip limits. |
| Three-finger horizontal swipe | Move the strip one step on release. Swipe left to advance. |
| Super+wheel | Slide the strip one step per wheel detent. |
| Super+Shift+Space | Toggle floating mode for the focused workspace in the default layout. |
| Super+left mouse drag | Move a floating window across outputs. |
| Super+right mouse drag | Resize a floating window from its lower right corner. |
| Super+Space | Run `rshell launcher`. |
| Super+E | Run `nautilus`. |
| Play, next, previous | Send the corresponding command to `playerctl`. |
| Volume up, down, mute | Use `pamixer` with five-point steps or toggle mute. |
| Brightness up, down | Use `brightnessctl` with five percent steps. |

The terminal test launches RTerm through Super+Return, checks both fullscreen
configures and closes it through Super+Q. The VM uses a fixed-color Wayland client
as the F12 fixture and checks captures across two Alt+Tab switches and close.
The VM clicks without moving the pointer after launch, both switches and close.
It checks each client for two button presses and two releases.
The default VM uses a stub to verify the RShell command and socket.
The NixOS module includes Nautilus for Super+E. The TTY and SDDM guests
open it on both logins, check that its window is visible and focused,
and close it with Super+Q.
Hardware controls still require a complete session.

### Standalone shell startup

Pass `--rshell` after the DRM device to launch `rshell` from PATH once
the first display is active. Set `RCOMP_SHELL` to override the initial
executable. Launcher shortcuts still use `rshell` from PATH. This also
works if the session starts without a connected display. The shell uses
RComp's Wayland socket. A shell exit leaves the compositor and application
clients running.

The NixOS launcher sets `RCOMP_RESTART_SHELL=1`. For a manual launch,
set this variable to opt in. After an unsuccessful exit, the shell worker
retries after 1, 2 and 4 seconds. A run of at least 60 seconds resets the
retry limit. The worker blocks on child exit without polling. It stops on
a launch or wait error, a clean exit, SIGINT, SIGHUP or SIGTERM. This lets
`rshell --replace` take over without a competing restart. A replacement
started outside RComp is responsible for its own recovery.

Run `RCOMP_TEST_SHELL_START=1 scripts/test-kms` with the layer harness
dependencies, `dbus-daemon` and `dbus-send`. The VM starts a private
session bus. It checks one shell launch, the Wayland socket name, the
command socket and the notification server's GetServerInformation reply.
It uses the installed shell executable with the guest's software Vulkan
driver. This check does not establish notification rendering or portal access.

`RCOMP_TEST_SESSION=1 scripts/test-kms` also requires the real bar.
It opens the launcher with Super+Space and types a desktop
entry name. Enter starts a Wayland application. The test checks the
application pixels before and after terminating the shell in the guest.
The application regains the 36 logical pixels reserved for the bar.

The installed RShell 0.24.0 answered ping in the VM without opening a
Wayland connection. Its GPUI build lacked the Wayland feature. The full
session test requires a Wayland build with the native RComp adapter.
Set `RCOMP_RSHELL_BINARY` to an unwrapped RShell executable to test a
local build without replacing the installed package. For example, run
`RCOMP_RSHELL_BINARY=../rshell/target/debug/rshell RCOMP_TEST_SESSION=1 scripts/test-kms`.
The local adapter has not shipped in the default desktop profile.

### Standalone pointer

The legacy KMS backend uses a 64 × 64 ARGB hardware cursor on each active
display. The default arrow scales from 24 logical pixels. Pointer motion
updates the cursor position without submitting a primary frame. A client can
hide the pointer or supply an ARGB8888 or XRGB8888 image in shared memory
or a linear DMA-BUF.
The compositor saves images up to 256 × 256 pixels. It scales the image and
hotspot for the active output. It reuses two buffers so motion alone does
not upload the image again. Cursor frame callbacks use a refresh timer that
runs only while the active cursor has outstanding requests.

The VM checks visibility after VT resume, application switches, close and
crossing between displays. A crosshair fixture commits its image before
the pointer enters, requests two frames and reuses the image after Alt+Tab.

If a driver rejects the cursor, Vulkan blends the pointer into the output.
The renderer saves the covered rectangle and restores it after the staging
copy. Motion reuses the application texture. This path still reads back the
output and requires a page flip. A visible overlay prevents direct scanout.
The backend retries the hardware cursor after session resume.

Run `RCOMP_SOFTWARE_CURSOR=1 scripts/test-kms` to force the fallback at 5/3
scale. The test compares both corner captures with the expected pixels and
checks that pointer motion skips the application upload. Large images can
clip at 64 pixels.

Run `RCOMP_TEST_DMA_CURSOR=1 scripts/test-kms` with and without
`RCOMP_SOFTWARE_CURSOR=1`. The client waits for release, clears the ARGB
allocation and destroys its buffer before setting the cursor. RComp caches
a synchronized CPU copy at commit time. Motion reuses that copy. This path
does not import the cursor directly into Vulkan.

The cursor path applies the committed buffer transform and scale before
the viewport crop and destination size. The hotspot stays in surface units.
The hardware cursor, Vulkan overlay and screencopy use the same sampling
code. The capture and software cursor tests use a rotated 32 × 40 image
with a magenta border outside the crop. Both software captures matched
[the cursor reference](tests/cursor.html) with zero differing pixels at 5/3.

### Standalone workspace strip

Each display shows one position in a shared strip. Its left edge can advance
one position past the last occupied workspace. This leaves one empty slot
per display. Hidden empty slots disappear during compaction. Window ownership
uses stable identities, so renumbering keeps the window stacks intact.

The VM checks both displays after a slide, a jump to the trailing limit,
a return to workspace 1 and a window move in each direction. It also checks
keyboard focus and shortcut suppression. Keyboard navigation switches immediately.
A horizontal three-finger gesture previews the adjacent workspaces on
each display. The Vulkan pass clips each window to the moving workspace
and uses the receiving display's scale. Focus, ownership and client size
stay fixed until release. The strip stops at the first and last positions.

The preview uses staged composition, including for direct scanout clients.
Each output retains up to 64 preview textures with at most 64 MiB of pixel
data in total. A new buffer attachment invalidates that surface on every
output, even if the client reuses its buffer. A cache hit skips the upload
and the CPU read of a direct buffer. The preview still updates the position
and viewport. Returning to a stationary layout clears the cache.
On release, RComp updates focus and ownership for a committed step. It
adjusts the preview offset by one workspace so the content stays in place.
The remaining distance eases to zero over 180 ms using the Meniscus
ease-out curve (0.33, 1, 0.68, 1). Short swipes return to the original
position. Page flips drive the animation without an idle timer.
Reduced motion skips the release animation and keeps direct finger tracking.
RComp reads the first setting available in this order.

1. Meniscus policy `reducedMotion` in `/etc/meniscus/policy.json`.
2. The session override `RCOMP_REDUCED_MOTION` (`1` or `0`).
3. Meniscus `reducedMotion` in `$XDG_CONFIG_HOME/meniscus/overlay.json`.
4. RShell's `appearance.reduced_motion` in `$XDG_CONFIG_HOME/rshell/shell.json`
   or `$HOME/.config/rshell/shell.json`.
5. The default allows animation.

After startup a worker watches directory entries with inotify. It reads
regular files up to 1 MiB and retains the last valid value on a parse error.
Removing a file clears its setting. Each swipe release reads the latest
value without waiting for disk access. Three-finger navigation does not
start a window drag.

Standalone RComp publishes the Meniscus appearance contract on the session
bus without RShell. The service and interface are `org.meniscus.Appearance1`.
The object path is `/org/meniscus/Appearance1`. Meniscus core at `4819e55`
defines the schema. RComp defines the following D-Bus transport.

- `GetSnapshot() → s` returns a JSON string containing the complete
  `AppearanceSnapshot` with schema version 1.
- `Changed(s)` carries the same JSON format. Subscribe before the initial
  read. Apply replies and signals from the current owner through
  `AppearanceState::apply`. On an owner change, discard pending replies
  from the old owner, call `mark_disconnected`, and read again.
- Generation starts at 1. Only effective changes advance it. A slow bus
  can skip intermediate generations. The worker retains one pending snapshot.
  It retries with backoff up to 30 seconds while the bus or name is unavailable.

High contrast and reduced transparency follow policy, overlay, then shell
settings. Power saver uses policy then shell settings. The optional accent
comes from the saved shell color. Live wallpaper extraction remains open.
Nested sessions leave the desktop bus name alone.

Run `RCOMP_TEST_APPEARANCE=1 scripts/test-kms` to check the initial
snapshot, two live overlay changes and recovery after a private bus restart.
The VM runs without RShell.

Three-finger swipes use 400 libinput units per workspace. Release commits at
40% travel. A flick at or above 0.6 units per millisecond projects the
remaining travel from the last 150 ms. Vertical movement must stay below
horizontal travel at release. Cancellation, a session pause, a device removal,
an output change or another navigation action clears the gesture.

Run `nix-shell --run 'RCOMP_TEST_SWIPE=1 scripts/test-kms'` to replace the
wheel steps in the dual-output test with left and right swipes. The guest
creates a virtual three-contact touchpad through uinput. It holds each
swipe before release and checks clipping on both displays against the
reported offsets. It replaces a client buffer during the reverse swipe and
checks both the new pixels and the restored frame. It also checks focus
and compares the resulting frames with keyboard navigation. The upload
counter measures input texture bytes. The reuse counter totals the bytes
that the same draws would upload without the cache. Neither counter
measures output readback or frame latency.

The VM also checks a short swipe, both commit directions and the final
stationary frames. Add `RCOMP_REDUCED_MOTION=1` to the same test to check
immediate placement with no intermediate release frames. Use
`RCOMP_TEST_PREFERENCES=1` with `RCOMP_TEST_SWIPE=1` to check live RShell
settings, managed override and policy removal in the guest.

### Standalone tiling

The standalone default splits the last tile along its longer axis. Multiple
windows use eight logical pixels of outer space and four on each side of a
split. A single window gets the whole work area. Each tile supplies the XDG
configure size, pointer origin and Vulkan clip rectangle. Alt+Tab cycles
focus without rearranging the tiles. Super+F isolates the selected tile and
restores the split on exit. Set `RCOMP_LAYOUT=stack` to show one window at a
time instead.

Run `RCOMP_TEST_TILES=1 scripts/test-kms` for the default layout at 5/3 scale.
The VM checks both configure sizes, pointer focus, keyboard cycling, both
fullscreen orders and closing a tile. The fixed-size clients keep their
200 × 200 logical buffers. The test checks placement without stretching.
The standard strip and stationary-click suite selects the stacked layout.

Run `RCOMP_TEST_INPUT_REGION=1 scripts/test-kms` at 5/3 scale. A floating
window restricts input to its right edge, resets the region, then restricts
it again. Each commit retargets the stationary pointer without moving
keyboard focus. Only the lower window receives the click. The four overlap
captures were byte-identical. The pass-through frame matched
`tests/input-region.html#pass` at 1280 × 800 with zero differing pixels.

The Vulkan staging path retains the last tiled output. When one client
updates, RComp clears its previous image and uploads only its new image.
It clips both image rectangles to the tile. The next back buffer receives
the bounding rectangle of the last two updates. A layout change, a software
cursor or a session resume forces full readback.

The VM shrinks the left client to 100 × 100 and restores it. It compares the
whole output after each change. With frame statistics enabled, the two
updates upload 40,000 and 160,000 application bytes. The second readback
covers 333 × 333 pixels (443,556 bytes). The same test on dev.73 read
620 × 774 pixels (1,919,520 bytes) for the whole tile. These counts
describe the requested transfers. They do not measure latency or bandwidth.

RComp collects committed XDG minimum sizes for each tiled workspace.
It keeps the split directions and gaps fixed. Each split stays as close to
half as its two subtrees allow. If the minimums exceed the work area on
one axis, that axis keeps its original splits. The other axis still honors
its minimums. Workspace previews use the same layout.

The VM changes the left minimum width to 480 logical pixels without a new
buffer. Both clients receive new sizes (480 and 264) and return to 372
each when the hint clears. All three captures matched the
[reference](tests/tile-minimum.html) at 5/3 scale with no pixel differences.
Hold Super and drag with the right mouse button over a tile to resize its
nearest shared edge. RComp keeps offsets in logical pixels per split while
the workspace has windows. It bounds the split by client minimums and
reserves 64 pixels of width or 48 pixels of height per side when possible.
The VM checks that the clients receive widths of 680 and 64, that the
resize state clears on release and that neither client receives the button.
The clipped buffer matched the drag reference at 5/3 scale with no pixel
differences. Damage within the client image and borders remain open.

### Floating workspaces

Super+Shift+Space changes the mode of one workspace. The mode follows its
stable identity. New windows inherit the mode. A floating workspace keeps
the positions and sizes of its windows across workspace switches, fullscreen
and layout changes. Closing a window discards its geometry. Clicking a
window raises it. Alt+Tab brings the lowest window to the front.

The initial layout staggers windows by 32 logical pixels. Super+left drag
moves a window. Super+right drag resizes from the lower right. RComp applies
the client's size hints within the output bounds. The default drag minimum
is 64 × 48 logical pixels. Overlapping windows repaint together.

An XDG toplevel can start a move or resize with a pointer press on its own
surface. RComp checks the seat and active grab serial. A resize keeps the
opposite edge or corner fixed. The client receives the resizing state until
button release. Super drags consume both button events. Client drags keep
the matching release.

The tiled VM suite checks stacking, movement, resizing, keyboard focus after
a workspace switch, fullscreen restoration and return to tiling. Run
`RCOMP_TEST_TILES=1 RCOMP_TEST_CLIENT_DRAG=1 scripts/test-kms` to repeat
the drag sequence through XDG requests. The probe sends a stale serial
before each valid request and checks the resize state transitions.
When the pointer enters another floating workspace, the window follows it.
The press offset and window size use logical coordinates. RComp updates the
preferred scale and keeps the window within the new output. Tiled workspaces
accept a drop on release. A fullscreen window blocks the drop. Resizes stay
on the original output.

Run `RCOMP_TEST_CROSS=1 scripts/test-kms` to check a continuous round trip
between outputs at 5/3 and 4/3 scale and a drop onto a tiled workspace.
The test checks both displays, scale changes, keyboard focus and button
release. The IPC watcher checks two move serials, one stable window ID,
both drop positions and cleanup on disconnect. The tiled suites check that
a resize leaves the last move record unchanged.

### Standalone layer surfaces

The KMS session advertises wlr-layer-shell v5. An explicit output selects
the display. An unassigned surface uses the display under the pointer.
The compositor configures the surface on its first commit. It applies
anchors, margins and exclusive zones in logical coordinates. Mapped panels
reserve space for applications. Removing a panel restores the work area.
A corner panel can select one anchored edge for its reservation.
Removing an output closes its panels.

Vulkan draws background and bottom surfaces below windows. Top and overlay
surfaces appear above them. Fullscreen hides all layers except overlays.
Layer input regions affect pointer targeting. The bar leaves keyboard
focus with the application. Layer buffers use staged composition.
Each output caches up to 64 panel textures within 64 MiB. A new buffer
invalidates the texture. Enable `RCOMP_FRAME_STATS=1` to compare panel
uploads with reused bytes. The layer test checks both counters.

Run `RCOMP_TEST_LAYER=1 scripts/test-kms` to test a 36 logical pixel top
bar at 5/3 scale. The guest checks the frame callback, pointer clicks,
keyboard focus and application configure sizes. It checks the pixels before
mapping, during use, in fullscreen, after restoring and after closing.
The overlay overlaps a colored application. Its XRGB padding byte is zero.
Vulkan must ignore that byte while preserving premultiplied ARGB alpha.

A panel with no keyboard interaction leaves typing with the selected
application. An on-demand panel takes focus on click. A visible exclusive
overlay takes priority over an exclusive top panel. Closing the overlay
restores the on-demand panel if it is still visible and eligible. Clicking
an application returns focus to it. Compositor shortcuts remain active.

The layer test also checks these transitions with three clients. It checks
the keyboard event logs for misdirected keys and compares the overlay
position and restored panel against the expected pixels. It also opens an
`xdg_popup` attached to a layer panel that extends below the bar. The test
checks unconstrained configure geometry, exact popup pixels, pointer and
keyboard routing while grabbed, outside-click dismissal, reopening, and
cleanup when the parent panel closes. Popup textures use the same per-output
cache with separate keys so they do not clip to the panel rectangle.

### Meniscus backdrop materials

Standalone RComp advertises [meniscus_material_manager_v1](src/meniscus-v1.xml).
Clients can call `set_material(surface, role, x, y, width, height)` before
`wl_surface.commit` on a layer surface, XDG popup or XDG toplevel. The rectangle uses
surface-local logical pixels. The last request replaces the previous hint.
It persists across commits and belongs to the surface. Omit shadows and
clear margins from the rectangle. Keep the client tint and text in the
premultiplied client buffer. If the global is absent, use a legible fallback.

Bind version 1 for plain blur. Version 2 also requests bevel optics on each
tagged rectangle. The hint keeps the version used at set time, including
after the manager is destroyed. RComp uses one cursor light across outputs.
Only the pointer-focused client receives `cursor_light` events. Binding
does not replay coordinates. Session lock suppresses delivery. The lock VM
moves the pointer while locked and checks delivery resumes after unlock.

The compositor uses Meniscus core's `SurfaceTag` wire names and policy.
`glass` uses half resolution. `frost` and `dark-frost` use half and quarter
resolution. The client chooses the light or dark tint. `none`, `paper`,
unknown roles and empty rectangles disable the effect. Opaque buffer
formats bypass blur. RShell's `appearance.reduced_transparency` and
`appearance.power_saver` also bypass it. The corresponding Meniscus policy
keys `reducedTransparency` and `powerSaver` take precedence.

The Vulkan passes sample the current output before drawing each tagged
surface. They share two RGBA16F textures per output. Grow the scratch area in
128-pixel steps around the filter footprint. Keep the sampling grid
aligned to four output pixels. Expand each source pass by the maximum
refracted offset, including the outer color channel. At scale 200/120
glass needs 39 pixels of padding and frost needs 31 pixels at the first
pass. Keep the final write inside the tagged rectangle.
Drop the textures on lock or when preferences disable blur. Also drop them
when there are no panels, popups or stacked floating windows.
The VM fixture requests 81,920 bytes of texture data instead of 2,560,000
for full-output intermediates. This excludes driver overhead and padding.
A full 3840×2160 effect still needs about 19.8 MiB. Scissors bound
the filter footprint and the final write. Cursor-only updates reuse the
composed image. The compositor does not receive app-internal drawing
layers. It cannot blur content hidden inside a flattened client buffer.

Run `RCOMP_TEST_MATERIAL=1 scripts/test-kms` for the fractional-scale
fixture in [the reference](tests/material.html). The VM checks a tagged
region, the sharp pixels outside it and live preference changes. A transparent
XDG toplevel above a background layer matched `#window` with zero differing
pixels. Clearing its hint without a new buffer restored the sharp frame.
In floating mode, the lower window changed from white to red while the
transparent upper window kept its buffer and hint. Both frames matched
`#stack` and `#stack-red` exactly, including the gradient at x=360. The
1280×800 llvmpipe capture matched the browser reference byte for byte. Use
`#none` for the unfiltered reference. At scale 200/120 on llvmpipe the
straight rim must preserve the gradient. The 266 previously changed pixels
came from insufficient filter padding. Glass over solid white now matches
the plain frame exactly. Moving the curved frost rim across the contrast
edge changed 454 pixels, all inside the bevel.
Toolkit adoption, rounded masks, projective tilt, and reuse of unchanged
backdrop regions between scene updates remain open. Measure GPU time
and copies before claiming a speedup.

For tilt, keep the backdrop in output coordinates. Project the panel face,
its rounded mask and its content together. Map input through the inverse
transform. Keep solid button tilt in the toolkit. A translucent control
over app content needs a separate layer or local filtering. Test motion
with a fixed background grid and with reduced motion enabled. Reuse a
filtered region only while its sampled backdrop and filter settings match.
Invalidate it on lock, output changes and damage inside the filter margin.

Toplevel `xdg_popup` surfaces reuse the same popup manager and texture cache.
Popups unconstrain against the owning output using the window's tile or
floating origin, render above windows and below top and overlay panels, and are
dismissed on unmap, workspace switch, fullscreen toggle, or session lock.
Run `RCOMP_TEST_TOPLEVEL_POPUP=1 scripts/test-kms` to verify exact popup pixels
extending outside a `360×300` logical window, click-inside and keyboard grab
routing, outside-click dismissal, reopening, and cleanup when the parent exits.

Run `RCOMP_TEST_RSHELL=1 scripts/test-kms` with the installed NixOS
RShell package and fontconfig. The VM runs the RShell layer harness with
its own Vulkan driver. It checks a control click and a click through the
panel to the application below. The guest retains no host shell settings.

### Standalone state feed

Run `rcomp --snapshot` for one JSON line or `rcomp --watch` for a stream
of complete snapshots. The client uses `$XDG_RUNTIME_DIR/${WAYLAND_DISPLAY}-ipc`.
Connect with a Unix stream socket and read without sending a request.
The first line contains current state. Later lines report changes. A reader
that falls behind may disconnect. Discard an incomplete line and reconnect.

Version 1 includes a session generation UUID. Use the generation and workspace
ID together as the key. Workspace numbers start at one and can change when
the strip compacts. Each workspace includes its window count and floating
mode. Outputs report their connector name, navigation focus, logical origin
and dimensions, scale in units of 1/120, visible workspace ID and output-local
work area. A headless session reports an empty output list.

Each output reports the numbered workspace ID in `underlying_workspace`.
It equals `workspace` unless a special workspace covers it. Match this ID
to `workspaces[].id` in the same snapshot for the number, window count
and floating mode.

Visible windows include `rect`. Each output lists visible layer surfaces in
`layers` from back to front. Entries include `namespace`, `layer` and `rect`.
Both rectangle types use output-local logical coordinates (`x`, `y`, `w`, `h`).

In `set_color`, omit `peak_nits` to keep the override, send a number to set
it or send `null` to clear it. Comparing with EDID defaults preserves saved
overrides. A settings read or write failure returns `unavailable` and leaves
the active color state unchanged. `outputs[].color` reports the requested
`sdr_white_in_hdr_nits`, `peak_luminance_nits`, `tone_map`,
`night_light_kelvin` and `auto_hdr` fields next to the effective state.
Comparison mode keeps the saved requested values in those fields.

For passive pointer sampling and drag tracking, send
`{"version":1,"generation":"SESSION_UUID","action":N,"cursor_position":null}`.
The reply includes `"cursor":{"x":...,"y":...}` in global logical
coordinates. `rcomp --cursor-position GENERATION ACTION` prints the same
reply. The query changes no compositor state and starts no timer.

A floating window move adds `workspace_drag` to the snapshot. Both
Super+left drag and an accepted XDG move request use the same fields.

- `phase: "begin"` identifies the window by its opaque `window` ID and
  the move by its session-local `serial`. These stay fixed across outputs.
- `phase: "end"` adds `position: [x, y]` in global logical coordinates
  and `source`, the window's workspace ID at release.
  Process a drop once, only after observing the matching begin in this
  session. Ignore an end in the first snapshot after reconnecting.
- The last result stays in subsequent snapshots until an applied drop, another move,
  unmap of the dragged window, lock, seat suspension or output rearrangement.
  If the record disappears during a move, dismiss the pane without a drop.
  The stream can coalesce intermediate states within one event loop turn.

Use `rcomp --drop-window GENERATION SERIAL WORKSPACE ACTION` to move the
released window to an existing workspace without following it. Use the
serial from the matching end and the target workspace ID from the same
session. The socket accepts the following command.

```json
{"version":1,"generation":"SESSION_UUID","action":52,"drop_window":{"serial":2,"workspace":3}}
```

The compositor resolves the window from the serial. It must still be
visible on its release workspace. An applied request consumes the serial,
even if the target is the source. A stale or consumed serial returns
`unavailable`. RShell still needs to connect its drag pane to this API.

During an active drag (`"phase":"begin"`), the socket accepts four
workspace-drag commands. They identify the dragged window by the same opaque
`window` ID used by the snapshot.

- `preview_drag_window` takes `{"window":"ID","workspace":ID,"x":0.0,"y":0.0}`
  and stores the target workspace and global logical position on the drag
  record. The snapshot adds `"preview":{"workspace":ID,"x":0.0,"y":0.0}`.
- `shrink_drag_window` takes `{"window":"ID"}` and marks the record
  `"shrunk":true`.
- `restore_drag_window` takes `{"window":"ID"}` and clears both fields.
  It accepts a matching end record so a late cleanup can clear a drag that
  already released.
- `refresh_drag_layout` takes `null` and returns `applied`. The snapshot feed
  already carries current window rectangles, output work areas and workspace
  IDs, so no separate layout transport exists.

`preview_drag_window` rejects an unknown workspace or window, requires finite
coordinates, and applies only to an active begin record. `shrink_drag_window`
applies only to an active begin record. `restore_drag_window` applies to any
record for the window. These requests return `unavailable` when the record or
state does not match. Releasing a drag clears both fields before publishing
the end phase. Unmap, drop, lock and output rearrangement remove the record.

`WallpaperBorder` stays client-side and is out of scope for compositor IPC.
RComp does not own wallpaper images, border geometry or theme accents. RShell
paints the wallpaper and its accent border with its own theme tokens. Do not
add a compositor command for this control.

Run `RCOMP_TEST_DROP=1 scripts/test-kms` for the complete cross-output
move and drop. The VM rejects stale sessions, old serials, missing targets
and replay. It checks that a drop into gaming leaves the strip in place
and restores the same window when gaming opens. The before, hidden and
restored frames matched `tests/workspace-drop.html` with zero differing pixels.

The compositor polls up to 32 subscribers with the seat and display. It does
not start a periodic timer. The session test counts connected endpoints
for the watcher and shell. It checks that only the watcher remains after
the shell exits.

Use `rcomp --logout GENERATION confirm ACTION` to end the standalone
session. The corresponding JSON command field is `"logout":"confirm"`.
Use the current generation from a snapshot. The compositor rejects a
stale generation, an inactive seat, a headless session or a locked session.
After accepting the request it replies and exits the KMS loop. This closes
Wayland connections immediately. Save work first. The command does not
prompt applications to save documents or terminate unrelated user services.

Use `rcomp --focus-workspace GENERATION ID ACTION` with the generation and
stable workspace ID from a snapshot. Choose an unsigned 64-bit action ID
to match the reply. The CLI prints the reply and exits with a failure status
if the compositor rejects the request.

A subscriber can send a newline-terminated JSON object on the same stream.
Replace the generation placeholder with the UUID from the first snapshot.

```json
{"version":1,"generation":"SESSION_UUID","action":43,"focus_workspace":0}
```

Only the sender receives the reply. It includes the live generation, version,
action and result. An `applied` reply confirms the navigation decision.
Observe the snapshot stream for changes. A request for the current workspace
can succeed without a new snapshot. Other results are `stale_session`,
`unsupported_version`, `inactive`, `unknown_workspace` and `unavailable`.
Malformed requests and lines over 1024 bytes close the connection.
A workspace already visible on another output stays there. An empty output
without the pointer has no keyboard target and returns `unavailable`.

Run `RCOMP_TEST_SESSION=1 scripts/test-kms` with `RCOMP_SCALE_120=160` and
again with `RCOMP_SCALE_120=200`. The test checks the stream from headless
startup through hotplug, panel reservation, application launch and shell
exit. It switches to workspace 2 with the keyboard, clicks workspace 1 on
the bar and checks that the application becomes visible and focused before
any CLI request. It repeats the switch with the CLI and compares a one-shot
snapshot with the session generation. Both scales passed with a local
RShell 0.25.0 development build and automatic DRM device selection.

### Window discovery

Standalone sessions advertise `ext-foreign-toplevel-list-v1`. Clients with
access to the display can read application IDs and window titles, including
those on hidden workspaces. Treat these strings as untrusted private data.
Do not log live snapshots in public reports.

Each mapped XDG toplevel has one identifier shared by Wayland and the
`windows` array in the IPC snapshot. Entries contain `id`, `title`, `app_id`,
`workspace`, `focused` and `visible`. Focus follows the keyboard seat.
Visibility means the window is in a connected output's layout. It does
not test occlusion. Switching workspaces preserves the identifier.
Unmapping closes the handle. Layer surfaces are excluded.

The session VM binds the list from a separate client after application
launch. It compares identifiers across both interfaces, switches workspaces,
changes the title and application ID, then verifies removal after close.
The standard list provides discovery only. The shell socket also accepts
`rcomp --focus-window GENERATION ID ACTION` and
`rcomp --close-window GENERATION ID ACTION`. Use the opaque window ID.
On the wire, replace the workspace field with one string field named
`focus_window` or `close_window`. Each request must have exactly one target.

Focus restores the workspace, selects the requested stack member and raises
a floating window. An exclusive shell panel blocks focus requests. Close
sends the XDG close event without changing focus. An applied close request
can still leave the window open if the application asks to save work.
Watch the feed for removal. An expired ID returns `unknown_window`.

The session test returns to a hidden window by ID, opens another client,
selects the original window, closes it and checks the remaining client.
It also checks stale session rejection and reuse of an expired ID.

Standalone sessions also advertise `zwlr_foreign_toplevel_management_v1`
version 3. It reports `title`, `app_id`, focus and fullscreen changes, and `closed` for mapped
toplevels and handles `activate`, `close`, `set_fullscreen`, and
`unset_fullscreen`. All mutating requests are ignored while the session is
locked.

`RCOMP_TEST_MANAGEMENT=1 scripts/test-kms` starts two windows and binds a
manager. It checks activation, fullscreen changes, title and app ID updates,
and rejection of actions while locked. After unlock it closes the target and
checks that the other window gains focus. Success prints `MANAGER_OK`.

### Keyboard layout

The seat keymap holds two groups, `es` and `us`. Each snapshot reports
`keyboard_layouts`, the ordered list of codes, and `keyboard_layout`, the code
of the effective group. `keyboard_layout` is `null` when the seat has no
keyboard.

Use `rcomp --keyboard-layout GENERATION es|us|next ACTION`. The `next` target
toggles the current layout. On the wire, send one string field named
`keyboard_layout` with the value `es`, `us` or `next`. The CLI rejects any other
value before it connects. A request for the current layout succeeds without a
snapshot change. The two keyboard groups stay opposite, so the device that
typed last keeps the chosen layout. Results are the same as for workspace
requests. A seat without a keyboard returns `unavailable`.

The session test selects each target, checks the snapshot after each reply and
rejects a stale generation and an unknown layout name.

### Session lock

The installed NixOS session uses swaylock with PAM until RShell provides
its own lock client. Super+L starts swaylock on the standalone backend.
When the locker takes focus while Super+L is still down, RComp consumes
the L release and clears the held shortcut. The lock VM holds the chord
through the focus change. It checks that the locker receives the Super
release alone and that the next plain L press and release reach the
application after unlock.

The RComp session target runs swayidle. It requests a lock before sleep,
on a logind lock event, or after 300 seconds of inactivity. Set
`programs.rcomp.idleLockSeconds` to change the timeout. The idle service
stops with the session. Locking does not request suspend.

The TTY and SDDM tests set a 20-second idle timeout. With RTerm focused,
they lock first with Super+L and then with `loginctl lock-session` on
the active seat0 session. Each request must start a locker within eight
seconds. Both tests check that RComp rejects workspace commands while
locked and restores terminal focus after PAM authentication. They check
that the idle service process exits on logout. The second login needs an
active idle service and an automatic lock. Both tests set the display
power timeout to 25 seconds. They check that the DRM connector turns
off, wakes on input and still rejects workspace commands until unlock.
Hardware fingerprint authentication and suspend still need separate checks.

Standalone sessions advertise `ext-session-lock-v1`. When a client requests a
lock, RComp cancels active gestures, drags, and popups, clears focus from
applications and panels, disables direct scanout, and invalidates every output.
It sends `locked` only after each active output has presented a cleared or lock
frame (or immediately when headless). A pending desktop flip cannot confirm
a new lock. Newly connected outputs start blank while locked.

A second lock request while locked receives `finished`. While locked,
compositor shortcuts, gestures, and IPC workspace or window actions are blocked.
Keyboard and pointer events reach only the lock surface for that output. If the
locking client exits without unlocking, the session stays locked and outputs
render solid black until unlocked by a new session state.

Run `RCOMP_TEST_LOCK=1 scripts/test-kms` to verify headless and active lock confirmation, second
lock rejection, isolated keyboard routing, exact `#00aa00` lock pixels, exact
pixel and focus restoration after unlock, and pure-black output after killing
the locking client. The VM sets distinct clipboard and primary selections
before locking. The locker binds both selection devices and must receive
no offers. After unlock, the VM reads both original values. Only the guest
fixture tools have background access. Locking does not revoke explicit
data-control access or cancel transfers already in progress.

### Screencopy

Standalone sessions advertise `zwlr_screencopy_manager_v1` version 3. Clients
can capture a full output or a logical region scaled and clamped to physical
pixels. RComp offers XRGB8888 shared memory and accepts ARGB8888 SHM
on copy. Version 3 also offers linear XRGB8888 DMA-BUF targets up to
8192 × 8192. Use a single writable plane at offset zero with the advertised
dimensions. The compositor validates both row spans and preserves padding.
It brackets CPU writes with DMA-BUF synchronization and reports completion
after the end operation. Direct scanout sources still use a CPU staging
copy. This path has no periodic timer.

Captures requested or copied while the session is locked fail immediately so
hidden desktop pixels cannot leak. Both full and regional captures honor
`overlay_cursor`. RComp blends the scaled hardware cursor into the copy
when requested. A software cursor is already in the KMS buffer. To hide
it, RComp reads back the saved background only when the capture intersects
the cursor footprint. This adds a GPU wait to those captures.

Run `RCOMP_TEST_CAPTURE=1 scripts/test-kms` for the hardware cursor plane
and `RCOMP_SOFTWARE_CURSOR=1 scripts/test-kms` for the fallback. Both
compare every RGB pixel with and without a clipped crosshair in a full
frame and a crop at 5/3 scale. They exercise SHM and exported virtio GPU
buffers. The DMA-BUF tests verify row and allocation padding and reject
a mismatched width without modifying the destination. The software test
repeats the full SHM captures after moving to the opposite corner.

Each manager tracks its last successful copy. A `copy_with_damage` request
for the same region and cursor mode waits for a new presentation. Hardware
cursor changes can complete a cursor-inclusive capture without a primary
flip. Software cursor changes wait for the flip. Cursor-free captures ignore
cursor-only changes. A pending flip delays reads until KMS presents the
selected buffer. No capture timer runs. Damage is conservative across the
output and covers the entire requested rectangle. Smaller damage rectangles
and GPU-native capture copies remain open.

The queue holds at most 64 requests. A lock, seat pause or lost output
fails outstanding copies. Destroying a frame cancels its request. The two
cursor tests run simultaneous recorders, check that a static scene waits,
move the cursor and close the client. Only the cursor-inclusive recorder
should wake on motion. The other must receive the cleared output.

`RCOMP_TEST_LOCK=1 scripts/test-kms` also verifies full-output capture
(`1280×800`), logical region capture (`60×60` at 5/3 scale -> `100×100`),
expected pixel content, cancellation of pending SHM and DMA-BUF captures
at lock, and rejection while locked. The pending DMA-BUF must retain its
sentinel bytes.

### Idle notifications

Standalone sessions advertise `ext_idle_notifier_v1` version 2. A client can ask
for an `idled` event after a timeout without input. RComp sends `resumed` on
the next input and starts the timeout again.

Keyboard keys, pointer motion, buttons, axis events, and touchpad swipes count
as input. RComp keeps no timers for this. The KMS loop uses the nearest
pending timeout as its poll deadline and checks the notifications after each
wake. With no pending notification, there is no extra wakeup.

Standalone sessions also advertise `zwp_idle_inhibit_manager_v1` version 1.
An inhibitor pauses `get_idle_notification` while its surface is in the
active scene. RComp checks mapped windows, visible panels and their popups.
During desktop lock only lock surfaces with a frame can inhibit idle.
Requests on hidden workspaces remain registered and take effect again when
the surface returns. When the last effective inhibitor disappears, RComp
restarts the ordinary idle window. Input-only deadlines stay unchanged.

For floating windows RComp subtracts the opaque images above the client
in paint order. It uses the same rounded physical bounds as Vulkan and
clips each image to its scaled buffer size. A single exposed pixel keeps
the inhibitor active. RComp treats buffers with an alpha channel as
potentially transparent. If subtraction leaves more than 256 fragments,
RComp keeps the inhibitor active to bound the work. This check covers
floating toplevels. It does not subtract panels or popups.

`RCOMP_TEST_IDLE=1 scripts/test-kms` binds a notifier, waits for `idled` after
300 ms, sends a key, waits for `resumed`, and prints `IDLE_OK`.
The same VM creates two inhibitors on a mapped window and a third on an
unmapped surface. Only the input-only notification may fire at first.
The VM drops one inhibitor and waits past the ordinary
deadline. After the last visible inhibitor is released, the ordinary
notification must wait a full 300 ms and then fire despite the unmapped
inhibitor. Success prints `INHIBIT_OK`.

The VM also places a 100 × 100 logical window with an inhibitor under a
200 × 200 opaque floating window. It checks that idle fires while covered,
stays paused when the upper buffer shrinks, fires again when the buffer
grows and stays paused after Alt+Tab raises the smaller window.
Success prints `VIDEO_RESTORED`.

### Locked display power

After 600 seconds of inactivity, standalone RComp turns off the DRM
connectors once the session lock is confirmed. The delay starts at the
last input or the end of inhibition. Set `programs.rcomp.displayOffSeconds`
to change the delay in the NixOS session. A nonempty `RCOMP_DPMS_MS`
overrides that setting in milliseconds. Set either value to `0` to disable
display sleep. The session idle service owns automatic lock
requests. RComp does not suspend the machine.

The seat poll uses a single deadline. Each output waits for its pending
flip before sleep. Sleeping outputs skip rendering. Input or unlock wakes
them and invalidates their scene and cursor. A failed off request disables
sleep on that head until resume or replacement.

`RCOMP_TEST_DPMS=1 scripts/test-kms` reads the virtual DRM connector state.
A window keeps its inhibitors for the whole test. The VM checks that
ordinary idle stays paused until the lock screen hides the window, that
flips stop during sleep and that keyboard input wakes the lock screen.
The VM waits for a second sleep,
unlocks, and checks that the output stays on. Physical panel power and
hardware wake latency still need hardware tests.

### Polkit authentication agent

The NixOS module starts `polkit-kde-authentication-agent-1` as the
`rcomp-polkit.service` user unit bound to `rcomp-session.target`. Set
`programs.rcomp.enablePolkitAgent = false` when the session supplies another
authentication agent.

On `0.2.0-dev.94` (`c1e8775`), `tests/session.nix`, `direnv exec . scripts/check`,
`nix-build --no-out-link`, `scripts/test-package`, and the assertions in
`RCOMP_TEST_LOCK=1 scripts/test-kms` passed. All five standalone KMS VM test
modes (`LOCK`, `DPMS`, `IDLE`, `CAPTURE`, `SOFTWARE_CURSOR`) passed on
`0.2.0-dev.94` after fixing interactive `rm` cleanup in `scripts/test-kms`
(`805e5a1`).

With `rshell-0.26.3` plus the RComp session adapter (`d4a6a4b`, cherry-picked
from `feat/rcomp-session-replace`), both TTY (`146.59s`) and SDDM (`109.71s`)
runs of `tests/login.nix` passed end-to-end (`6ab5b5f`): bar readiness on
`Virtual-1`, Nautilus launch/close, Polkit prompt cancel (`Escape`, exit 1) and
approval (`guest`, exit 0), `rterm` launch, `rshell` `SIGKILL` recovery,
bidirectional workspace switches (including clicking workspace chip 1 in the
restarted bar), logout teardown of
`rcomp`/`rshell`/`rterm`/`rcomp-idle`/`rcomp-polkit`, relogin, stale-session
rejection, DPMS sleep/wake, and unlock.
