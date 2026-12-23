{
  description = "viz: a persistent terminal workspace for coding agents";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
    systems.url = "github:nix-systems/default-linux";
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    inputs:
    inputs.flake-parts.lib.mkFlake { inherit inputs; } {
      imports = [ inputs.treefmt-nix.flakeModule ];

      systems = import inputs.systems;

      perSystem =
        {
          config,
          pkgs,
          self',
          ...
        }:
        {
          packages.blood-bin = pkgs.callPackage ./nix/blood-bin.nix { };

          devShells.default = pkgs.mkShellNoCC {
            packages = [
              self'.packages.blood-bin
              config.treefmt.build.wrapper
              pkgs.llvm # llvm-symbolizer, for the sanitizers
              pkgs.sqlite
            ];
          };

          treefmt.programs = {
            nixfmt.enable = true;
            statix.enable = true;
            deadnix.enable = true;
          };
        };
    };
}
