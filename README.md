# rcomp

A custom Wayland compositor for the R-suite desktop (`rshell`, `rterm`, and `meniscus`).

`rcomp` targets Smithay (Rust) with a Vulkan-only renderer (no OpenGL/EGL) so Meniscus backdrop blur, masked frost, chrome glints, and projective tilt effects share WGSL shaders with `retblast/gpui`.

See [PLAN.md](PLAN.md) for the architecture, NixOS baseline requirements, Vulkan frame pipeline, and phased roadmap.
