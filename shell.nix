{ pkgs ? import <nixpkgs> {} }:
pkgs.mkShell {
  nativeBuildInputs = with pkgs; [ cargo rustc rustfmt clippy pkg-config weston ];
  buildInputs = with pkgs; [ libxkbcommon wayland libinput udev ];
  LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (with pkgs; [ libxkbcommon wayland vulkan-loader ]);
}
