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

          # Shared libraries loaded at runtime by wgpu/winit (and helpers).
          runtimeLibs = [
            pkgs.dbus
            pkgs.fontconfig
            pkgs.libxkbcommon
            pkgs.vulkan-loader
            pkgs.wayland
            pkgs.libx11
            pkgs.libxcursor
            pkgs.libxi
            pkgs.libxrandr
            pkgs.libxcb
          ];
          # Programs viz shells out to: git for the server, xdg-open for the desktop.
          runtimeBins = [
            pkgs.git
            pkgs.xdg-utils
          ];

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              (craneLib.fileset.commonCargoSources ./.)
              ./crates/viz-client/assets
              ./crates/viz-client/themes
              ./crates/viz-server/migrations
            ];
          };

          commonArgs = {
            inherit src;
            strictDeps = true;
            buildInputs = runtimeLibs;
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

          # The `sqlx` query macros check against a disposable SQLite database
          # built from the server migrations under `dir`.
          sqlxDatabases = dir: ''
            export DATABASE_URL="sqlite:${dir}/sqlx-server.sqlite3"
            rm -f "${dir}/sqlx-server.sqlite3"*
            sqlx database create --database-url "$DATABASE_URL"
            sqlx migrate run --database-url "$DATABASE_URL" --source crates/viz-server/migrations
          '';
          sqlxPreBuild = sqlxDatabases "$TMPDIR";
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
                  pkgs.patchelf
                  pkgs.sqlx-cli
                ];
                preBuild = sqlxPreBuild;
                postInstall = lib.optionalString (pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform) ''
                  installShellCompletion --cmd viz \
                    --bash <($out/bin/viz completions bash) \
                    --fish <($out/bin/viz completions fish) \
                    --zsh <($out/bin/viz completions zsh)
                '';
                postFixup = ''
                  patchelf --add-rpath "${lib.makeLibraryPath runtimeLibs}" "$out/bin/viz"
                  wrapProgram "$out/bin/viz" --prefix PATH : "${lib.makeBinPath runtimeBins}"
                '';
              }
            );
            default = self'.packages.viz;
          };

          devShells.default = craneLib.devShell {
            packages = [
              pkgs.cargo-llvm-cov
              pkgs.cargo-nextest
              pkgs.clang
              pkgs.just
              pkgs.mold
              pkgs.pkg-config
              pkgs.python3
              pkgs.sqlx-cli
              config.treefmt.build.wrapper
            ];
            buildInputs = runtimeLibs;

            LD_LIBRARY_PATH = lib.makeLibraryPath runtimeLibs;
            shellHook = ''
              mkdir -p target
            ''
            + sqlxDatabases "$PWD/target";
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
