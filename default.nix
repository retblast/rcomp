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
  cargoLock.outputHashes."meniscus-core-0.1.0" = "sha256-9OPrg4PPGUA/apwk2xe/aC1s86tEFQOplgtIGE+XnZo=";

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
