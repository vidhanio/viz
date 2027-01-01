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

          checks =
            let
              hmLib = pkgs.lib // {
                hm.dag.entryAfter = _deps: data: data;
              };
              hmEval = pkgs.lib.evalModules {
                specialArgs = {
                  inherit pkgs;
                };
                modules = [
                  { _module.args.lib = hmLib; }
                  (
                    { lib, ... }:
                    {
                      options = {
                        home = {
                          packages = lib.mkOption {
                            type = lib.types.listOf lib.types.package;
                            default = [ ];
                          };
                          sessionVariables = lib.mkOption {
                            type = lib.types.attrsOf lib.types.str;
                            default = { };
                          };
                          activation = lib.mkOption {
                            type = lib.types.attrsOf lib.types.anything;
                            default = { };
                          };
                        };
                        xdg = {
                          configHome = lib.mkOption {
                            type = lib.types.str;
                            default = "/tmp/hm-config";
                          };
                          stateHome = lib.mkOption {
                            type = lib.types.str;
                            default = "/tmp/hm-state";
                          };
                          configFile = lib.mkOption {
                            type = lib.types.attrsOf lib.types.anything;
                            default = { };
                          };
                        };
                        systemd.user = {
                          sockets = lib.mkOption {
                            type = lib.types.attrsOf lib.types.anything;
                            default = { };
                          };
                          services = lib.mkOption {
                            type = lib.types.attrsOf lib.types.anything;
                            default = { };
                          };
                        };
                      };
                    }
                  )
                  self.homeModules.viz
                  {
                    programs.viz = {
                      enable = true;
                      package = self'.packages.viz;
                      settings = {
                        machine_id = 1;
                        default_harness = "claude";
                        sessions = {
                          idle_timeout = "15m";
                          max_idle = 8;
                          max_background = 4;
                        };
                        harnesses.claude = {
                          program = "claude-agent-acp";
                          args = [ "--stdio" ];
                          acp_version = 2;
                          models = [
                            "sonnet"
                            "opus"
                          ];
                          efforts = [
                            "low"
                            "medium"
                            "high"
                          ];
                          default_model = "sonnet";
                          default_effort = "medium";
                        };
                        presets.fast = {
                          harness = "claude";
                          model = "sonnet";
                          effort = "low";
                        };
                      };
                    };
                  }
                ];
              };
              hmConfigFile = hmEval.config.xdg.configFile."viz/config.toml".source;
              hmService = hmEval.config.systemd.user.services.viz.Service;
            in
            {
              viz = self'.packages.viz;
              home-module-config =
                assert hmService.Type == "notify";
                assert hmService.NotifyAccess == "all";
                assert
                  hmService.RestartPreventExitStatus == [
                    2
                    78
                  ];
                pkgs.runCommand "viz-home-module-validate" { } ''
                  mkdir -p cfg/viz
                  ln -s ${hmConfigFile} cfg/viz/config.toml
                  ${pkgs.lib.getExe self'.packages.viz} server validate --config "$PWD/cfg/viz/config.toml" --json > "$out"
                '';
            };

          devShells.default = blood.mkDevShell {
            src = ./.;
            seedDeps = false;
            packages = [
              config.treefmt.build.wrapper
              pkgs.just
            ];
            shellHook = ''
              # Keep one compiler store per checkout and Blood toolchain vintage, outside Blood's source tree.
              if [ -z "''${BLOOD_DB:-}" ]; then
                checkout=$(printf %s "$PWD" | sha256sum | cut -c1-16)
                export BLOOD_DB="''${XDG_CACHE_HOME:-$HOME/.cache}/viz-blood/$checkout-${
                  builtins.substring 0 8 (baseNameOf (toString blood-src))
                }"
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
