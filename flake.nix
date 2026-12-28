{
  description = "viz: a persistent terminal workspace for coding agents";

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
          blood-ui = inputs.blood-nix.packages.${system}.blood-ui;
          blood-src = inputs.blood-nix.packages.${system}.blood.source;
        in
        {
          packages = {
            viz = pkgs.callPackage ./nix/viz.nix {
              inherit (blood) buildBloodPackage;
              inherit blood-ui blood-src;
            };
            default = self'.packages.viz;
          };

          checks.viz = self'.packages.viz;

          # The Blood that package.lock pins, with Git, Clang, LLD and native UI libraries.
          devShells.default = blood.mkDevShell {
            src = ./.;
            seedDeps = false;
            buildInputs = [ blood-ui ];
            packages = [
              config.treefmt.build.wrapper
              pkgs.just
              pkgs.llvm # llvm-symbolizer, for the sanitizers
              pkgs.resvg
              pkgs.sqlite
              pkgs.tmux
            ];
            shellHook = ''
              # Blood can't compile `ui` as a fetched dep on Linux yet (anomalyco/blood#229);
              # stage the matching Blood release's ui/tui workspace members under gitignored `pkg/`.
              if [ ! -f pkg/.vendor-rev ] || [ "$(cat pkg/.vendor-rev)" != "${blood-src}:v3" ]; then
                rm -rf pkg/{abi,ansi,color,fuzzy,gpu,html,http,md,motion,schedule,terminal,tls,tui,ui,verify}
                cp -r --no-preserve=mode "${blood-src}"/pkg/{abi,ansi,color,fuzzy,gpu,html,http,md,motion,schedule,terminal,tls,tui,ui,verify} pkg/
                rm -f pkg/ui/app/guide_tests.blood
                printf '%s:v3\n' "${blood-src}" > pkg/.vendor-rev
              fi
            '';
          };

          treefmt.programs = {
            nixfmt.enable = true;
            statix.enable = true;
            deadnix.enable = true;
          };
        };
    };
}
