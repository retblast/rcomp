{
  description = "RComp Wayland compositor";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
    in
    {
      devShells.${system}.default = import ./shell.nix { inherit pkgs; };
      packages.${system}.default = import ./default.nix { inherit pkgs; };
      nixosModules.default = import ./nixos-module.nix;
    };
}
