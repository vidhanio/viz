{
  description = "viz: a persistent workspace for coding agents";

  inputs = {
    blood-nix.url = "github:grisetio/blood-nix";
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
        let
          blood = inputs.blood-nix.lib.${system};
          blood-src = inputs.blood-nix.packages.${system}.blood.source;
          blood-pkgs = import ./nix/blood-pkgs.nix;
        in
        {
          packages = {
            viz = pkgs.callPackage ./nix/viz.nix {
              inherit (blood) buildBloodPackage;
              inherit blood-src;
            };
            default = self'.packages.viz;
          };

          checks.viz = self'.packages.viz;

          devShells.default = blood.mkDevShell {
            src = ./.;
            seedDeps = false;
            packages = [
              config.treefmt.build.wrapper
              pkgs.just
              pkgs.python3
            ];
            shellHook = ''
              # Keep one compiler store per checkout, outside Blood's source tree.
              if [ -z "''${BLOOD_DB:-}" ]; then
                checkout=$(printf %s "$PWD" | sha256sum | cut -c1-16)
                export BLOOD_DB="''${XDG_CACHE_HOME:-$HOME/.cache}/viz-blood/$checkout"
              fi
              # Stage matching upstream Blood packages into gitignored `vendor/*` (see nix/blood-pkgs.nix).
              if [ ! -f vendor/.vendor-rev ] || [ "$(cat vendor/.vendor-rev)" != "${blood-src}:${blood-pkgs.rev}" ]; then
                ${blood-pkgs.stageCmd blood-src "vendor"}
                printf '%s:%s\n' "${blood-src}" "${blood-pkgs.rev}" > vendor/.vendor-rev
              fi
            '';
          };

          treefmt.projectRootFile = "flake.nix";
          treefmt.programs = {
            nixfmt.enable = true;
            statix.enable = true;
            deadnix.enable = true;
          };
        };
    };
}
