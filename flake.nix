{
  description = "viz: persistent ACP threads and tasks across environments";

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
    crane.url = "github:ipetkov/crane";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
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
          lib,
          pkgs,
          self',
          system,
          ...
        }:
        let
          craneLib = (inputs.crane.mkLib pkgs).overrideToolchain (
            p:
            p.rust-bin.stable."1.99.1".default.override {
              extensions = [
                "rust-src"
                "rust-analyzer"
                "llvm-tools"
              ];
            }
          );

          # Programs viz shells out to: git for the server, xdg-open for the TUI.
          runtimeBins = [
            pkgs.git
            pkgs.xdg-utils
          ];

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              (lib.fileset.difference (craneLib.fileset.commonCargoSources ./.) ./crates/viz-desktop)
              ./crates/viz-app/assets
              ./crates/viz-app/themes
              ./crates/viz-server/migrations
              ./.sqlx
            ];
          };

          commonArgs = {
            inherit src;
            SQLX_OFFLINE = "true";
            strictDeps = true;
            nativeBuildInputs = [
              pkgs.pkg-config
            ]
            ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [
              pkgs.clang
              pkgs.mold
            ];
            cargoVendorDir = craneLib.vendorCargoDeps { inherit src; };
          };
          packageArgs = commonArgs // {
            cargoExtraArgs = "--locked --package viz";
          };
          cargoArtifacts = craneLib.buildDepsOnly (packageArgs // { doCheck = false; });
        in
        {
          _module.args.pkgs = import inputs.nixpkgs {
            inherit system;
            overlays = [ inputs.rust-overlay.overlays.default ];
          };

          packages = {
            viz = craneLib.buildPackage (
              packageArgs
              // {
                inherit cargoArtifacts;
                pname = "viz";
                meta.mainProgram = "viz";
                doCheck = false;
                nativeBuildInputs = commonArgs.nativeBuildInputs ++ [
                  pkgs.installShellFiles
                  pkgs.makeWrapper
                ];
                postInstall = lib.optionalString (pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform) ''
                  installShellCompletion --cmd viz \
                    --bash <($out/bin/viz completions bash) \
                    --fish <($out/bin/viz completions fish) \
                    --zsh <($out/bin/viz completions zsh)
                  mkdir -p "$out/share/nushell/vendor/autoload"
                  "$out/bin/viz" completions nushell > "$out/share/nushell/vendor/autoload/viz.nu"
                '';
                postFixup = ''
                  wrapProgram "$out/bin/viz" --prefix PATH : "${lib.makeBinPath runtimeBins}"
                '';
              }
            );
            default = self'.packages.viz;
            blood-bin = pkgs.callPackage ./nix/blood-bin.nix { };
          };

          devShells.default = craneLib.devShell {
            SQLX_OFFLINE = "true";
            packages = [
              self'.packages.blood-bin
              pkgs.cargo-llvm-cov
              pkgs.cargo-nextest
              pkgs.clang
              pkgs.just
              pkgs.mold
              pkgs.pkg-config
              pkgs.sqlx-cli
              config.treefmt.build.wrapper
            ];
            shellHook = ''
              mkdir -p target
            '';
          };

          treefmt = {
            programs = {
              nixfmt.enable = true;
              statix.enable = true;
              deadnix.enable = true;
              taplo.enable = true;
              rustfmt = {
                enable = true;
                package = pkgs.rust-bin.nightly.latest.rustfmt;
              };
            };
            settings.global.excludes = [
              "*.lock"
              ".envrc"
              "*/.gitignore"
              ".gitignore"
            ];
          };
        };
    };
}
