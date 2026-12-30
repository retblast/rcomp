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
    "meniscus-core-0.3.0" = "sha256-RfAJbcS8RTbRaXkz/qWCsNDkz1ESigMcymwN/4HLQ14=";
    "naga-31.0.1" = "sha256-HRs6Dox2zZZ60++39Jh/uQ/QnpaforxqbCOHxdyVrX4=";
    "naga-types-31.0.1" = "sha256-HRs6Dox2zZZ60++39Jh/uQ/QnpaforxqbCOHxdyVrX4=";
    "wgpu-31.0.1" = "sha256-HRs6Dox2zZZ60++39Jh/uQ/QnpaforxqbCOHxdyVrX4=";
    "wgpu-core-31.0.1" = "sha256-HRs6Dox2zZZ60++39Jh/uQ/QnpaforxqbCOHxdyVrX4=";
    "wgpu-core-deps-linux-android-bsd-31.0.1" = "sha256-HRs6Dox2zZZ60++39Jh/uQ/QnpaforxqbCOHxdyVrX4=";
    "wgpu-core-deps-windows-31.0.1" = "sha256-HRs6Dox2zZZ60++39Jh/uQ/QnpaforxqbCOHxdyVrX4=";
    "wgpu-hal-31.0.1" = "sha256-HRs6Dox2zZZ60++39Jh/uQ/QnpaforxqbCOHxdyVrX4=";
    "wgpu-naga-bridge-31.0.1" = "sha256-HRs6Dox2zZZ60++39Jh/uQ/QnpaforxqbCOHxdyVrX4=";
    "wgpu-sync-31.0.1" = "sha256-HRs6Dox2zZZ60++39Jh/uQ/QnpaforxqbCOHxdyVrX4=";
    "wgpu-types-31.0.1" = "sha256-HRs6Dox2zZZ60++39Jh/uQ/QnpaforxqbCOHxdyVrX4=";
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
