{ pkgs ? import <nixpkgs> { } }:

let
  inherit (pkgs) lib;
  manifest = builtins.fromTOML (builtins.readFile ./Cargo.toml);
in
pkgs.rustPlatform.buildRustPackage {
  pname = manifest.package.name;
  inherit (manifest.package) version;

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      ./examples
      ./LICENSE.smithay
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;
  cargoLock.outputHashes = {
    "meniscus-core-0.3.0" = "sha256-KjErOdH7UcE8Pwv9yBVYApzP6Cvk3rn4q+Qz8hgX5i0=";
    "naga-31.0.1" = "sha256-36bQyHuERQ5PB8V6osOC7w5vs4AjkfGbY1eoJ91dBLA=";
    "naga-types-31.0.1" = "sha256-36bQyHuERQ5PB8V6osOC7w5vs4AjkfGbY1eoJ91dBLA=";
    "wgpu-31.0.1" = "sha256-36bQyHuERQ5PB8V6osOC7w5vs4AjkfGbY1eoJ91dBLA=";
    "wgpu-core-31.0.1" = "sha256-36bQyHuERQ5PB8V6osOC7w5vs4AjkfGbY1eoJ91dBLA=";
    "wgpu-core-deps-linux-android-bsd-31.0.1" = "sha256-36bQyHuERQ5PB8V6osOC7w5vs4AjkfGbY1eoJ91dBLA=";
    "wgpu-core-deps-windows-31.0.1" = "sha256-36bQyHuERQ5PB8V6osOC7w5vs4AjkfGbY1eoJ91dBLA=";
    "wgpu-hal-31.0.1" = "sha256-36bQyHuERQ5PB8V6osOC7w5vs4AjkfGbY1eoJ91dBLA=";
    "wgpu-naga-bridge-31.0.1" = "sha256-36bQyHuERQ5PB8V6osOC7w5vs4AjkfGbY1eoJ91dBLA=";
    "wgpu-sync-31.0.1" = "sha256-36bQyHuERQ5PB8V6osOC7w5vs4AjkfGbY1eoJ91dBLA=";
    "wgpu-types-31.0.1" = "sha256-36bQyHuERQ5PB8V6osOC7w5vs4AjkfGbY1eoJ91dBLA=";
  };

  nativeBuildInputs = [ pkgs.pkg-config ];
  buildInputs = with pkgs; [
    libinput
    libxkbcommon
    seatd
    udev
    wayland
  ];

  # Keep dynamically loaded libraries local to the compositor.
  postFixup = ''
    patchelf --add-rpath "${lib.makeLibraryPath [ pkgs.vulkan-loader pkgs.wayland pkgs.libxkbcommon ]}" "$out/bin/rcomp"
  '';

  meta = {
    mainProgram = "rcomp";
    platforms = lib.platforms.linux;
  };
}
