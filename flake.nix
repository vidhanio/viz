{
  description = "viz: a persistent terminal workspace for coding agents";

  nixConfig = {
    extra-substituters = [ "https://blood-nix.cachix.org" ];
    extra-trusted-public-keys = [
      "blood-nix.cachix.org-1:Rn5z1w6gncVJEeeT/Ym9s8AWbNj0b3lVwe9UP3d5tgI="
    ];
  };

  inputs = {
    blood-nix.url = "github:polyvariant/blood-nix";
    nixpkgs.follows = "blood-nix/nixpkgs";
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
    inputs@{ self, ... }:
    inputs.flake-parts.lib.mkFlake { inherit inputs; } {
      imports = [ inputs.treefmt-nix.flakeModule ];

      systems = import inputs.systems;
      flake.homeModules = {
        viz = import ./nix/home-module.nix { inherit self; };
        default = self.homeModules.viz;
      };

      perSystem =
        {
          config,
          pkgs,
          self',
          system,
          ...
        }:
        {
          _module.args.pkgs = import inputs.nixpkgs {
            inherit system;
            overlays = [ inputs.blood-nix.overlays.default ];
          };

          packages = {
            blood-bin = pkgs.blood;
            viz = pkgs.callPackage ./nix/viz.nix { };
            default = self'.packages.viz;
          };

          checks.viz = self'.packages.viz;

          devShells.default = pkgs.mkShell.override { stdenv = pkgs.bloodStdenv; } {
            packages = [
              pkgs.blood
              config.treefmt.build.wrapper
              pkgs.llvm # llvm-symbolizer, for the sanitizers
              pkgs.sqlite
              pkgs.tmux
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
