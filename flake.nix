{
  description = "viz: persistent ACP threads and tasks across environments";

  nixConfig = {
    extra-substituters = [ "https://nix-community.cachix.org" ];
    extra-trusted-public-keys = [
      "nix-community.cachix.org-1:mB9FSh9qf2dCimDSUo8Zy7bkq5CX+/rkCWyvRCYg3Fs="
    ];
  };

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
              ];
            }
          );

          linkedLibs = [
            pkgs.libxkbcommon
            pkgs.wayland
          ];
          desktopRuntimeLibs = [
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
          desktopRuntimeBins = [
            pkgs.xdg-utils
            pkgs.fontconfig.bin
            pkgs.openssh
          ];

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              (craneLib.fileset.commonCargoSources ./.)
              ./crates/viz-desktop/themes
              ./crates/viz-desktop/icons
              ./crates/viz-server/migrations
            ];
          };
          # Keep this list in sync with `RATCHETED_CRATES` in
          # `crates/xtask/src/main.rs`; the strict pass itself is delegated to
          # xtask so the lint set has one source of truth.
          ratchetedCrates = [
            "viz"
            "viz-acp"
            "viz-client"
            "viz-config"
            "viz-desktop"
            "viz-draft-markdown"
            "viz-git"
            "viz-protocol"
            "viz-rpc"
            "viz-server"
            "viz-transcript"
            "viz-tui"
            "xtask"
          ];
          workspaceCrates = lib.mapAttrsToList (
            dir: _: (lib.importTOML ./crates/${dir}/Cargo.toml).package.name
          ) (lib.filterAttrs (_: type: type == "directory") (builtins.readDir ./crates));
          # Crates outside the ratchet get only the default lints.
          unratchetedCrates = lib.subtractLists ratchetedCrates workspaceCrates;
          commonArgs = {
            inherit src;
            strictDeps = true;
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.rustPlatform.bindgenHook
            ];
            cargoVendorDir = craneLib.vendorCargoDeps {
              inherit src;
              overrideVendorGitCheckout =
                ps: drv:
                if lib.any (p: lib.hasPrefix "git+https://github.com/anomalyco/rune" (p.source or "")) ps then
                  drv.overrideAttrs {
                    preInstall = ''
                      find . -name Cargo.toml.orig -delete
                      rm -rf spikes
                      mkdir -p crates/rune-text/assets
                      cp crates/rune/assets/Inter-{Regular,Medium,SemiBold}.ttf crates/rune-text/assets/
                      substituteInPlace crates/rune-text/src/fonts/default_fonts.rs \
                        --replace-fail '../../../rune/assets/' '../../assets/'
                    '';
                  }
                else
                  drv;
            };
          };
          headlessArgs = commonArgs // {
            cargoExtraArgs = "--locked --package viz --no-default-features";
          };
          desktopArgs = commonArgs // {
            buildInputs = linkedLibs ++ [ pkgs.dbus ];
            cargoExtraArgs = "--locked --package viz";
          };
          workspaceArgs = desktopArgs // {
            cargoExtraArgs = "--locked --workspace";
          };
          headlessArtifacts = craneLib.buildDepsOnly (headlessArgs // { doCheck = false; });
          desktopArtifacts = craneLib.buildDepsOnly (desktopArgs // { doCheck = false; });
          workspaceArtifacts = craneLib.buildDepsOnly (workspaceArgs // { doCheck = false; });

          # The server runs harnesses and SSH peers, so both builds find ssh and
          # git on PATH.
          serverBins = [
            pkgs.openssh
            pkgs.git
          ];
          viz =
            args: cargoArtifacts: pname: wrapArgs:
            craneLib.buildPackage (
              args
              // {
                inherit cargoArtifacts pname;
                meta.mainProgram = "viz";
                doCheck = false;
                nativeBuildInputs = commonArgs.nativeBuildInputs ++ [
                  pkgs.makeWrapper
                  pkgs.installShellFiles
                  pkgs.sqlx-cli
                ];
                preBuild = ''
                  export DATABASE_URL="sqlite:$TMPDIR/sqlx-build.sqlite3"
                  rm -f "$TMPDIR/sqlx-build.sqlite3"*
                  sqlx database create
                  sqlx migrate run --source crates/viz-server/migrations
                '';
                # Each registration calls back into `viz` at completion time, so
                # ids come live from the server.
                postInstall = lib.optionalString (pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform) ''
                  installShellCompletion --cmd viz \
                    --bash <(COMPLETE=bash $out/bin/viz) \
                    --fish <(COMPLETE=fish $out/bin/viz) \
                    --zsh <(COMPLETE=zsh $out/bin/viz) \
                    --nushell <(COMPLETE=nushell $out/bin/viz)
                '';
                postFixup = ''
                  wrapProgram $out/bin/viz ${
                    lib.escapeShellArgs (
                      [
                        "--prefix"
                        "PATH"
                        ":"
                        (lib.makeBinPath serverBins)
                      ]
                      ++ wrapArgs
                    )
                  }
                '';
              }
            );

        in
        {
          _module.args.pkgs = import inputs.nixpkgs {
            inherit system;
            overlays = [ inputs.rust-overlay.overlays.default ];
          };

          packages = {
            viz = viz desktopArgs desktopArtifacts "viz" [
              "--prefix"
              "LD_LIBRARY_PATH"
              ":"
              (lib.makeLibraryPath desktopRuntimeLibs)
              "--suffix"
              "PATH"
              ":"
              (lib.makeBinPath desktopRuntimeBins)
            ];
            headless = viz headlessArgs headlessArtifacts "viz-headless" [ ];
            default = self'.packages.viz;
          };

          checks = {
            clippy = craneLib.mkCargoDerivation (
              workspaceArgs
              // {
                cargoArtifacts = workspaceArtifacts;
                pnameSuffix = "-clippy";
                # Match `cargo xtask verify`: debug assertions enable the
                # desktop scene fixtures that `--all-targets` compiles.
                CARGO_PROFILE = "dev";
                nativeBuildInputs = commonArgs.nativeBuildInputs ++ [
                  craneLib.clippy
                  pkgs.sqlx-cli
                ];
                preBuild = ''
                  export DATABASE_URL="sqlite:$TMPDIR/sqlx-build.sqlite3"
                  rm -f "$TMPDIR/sqlx-build.sqlite3"*
                  sqlx database create
                  sqlx migrate run --source crates/viz-server/migrations
                '';
                # Like `cargo xtask verify`: the default lints for crates outside
                # the ratchet, skipped when there are none, then the strict pass
                # with xtask's package list and lint set.
                buildPhaseCargoCommand = lib.concatLines (
                  lib.optional (unratchetedCrates != [ ]) (
                    "cargoWithProfile clippy --locked --all-targets --no-deps "
                    + lib.concatMapStringsSep " " (name: "--package ${name}") unratchetedCrates
                    + " -- --deny warnings"
                  )
                  ++ [ "cargo xtask verify --strict-clippy-only" ]
                );
              }
            );
          };

          devShells.default = craneLib.devShell {
            packages = [
              pkgs.cargo-edit
              pkgs.cargo-deny
              pkgs.cargo-nextest
              pkgs.rustPlatform.bindgenHook
              pkgs.clang
              pkgs.mold
              pkgs.pkg-config
              pkgs.nil
              pkgs.python3
              pkgs.sccache
              pkgs.sqlx-cli
              config.treefmt.build.wrapper
            ]
            ++ linkedLibs;

            LD_LIBRARY_PATH = lib.makeLibraryPath desktopRuntimeLibs;
            RUSTC_WRAPPER = "${pkgs.sccache}/bin/sccache";
            SCCACHE_DIR = "/tmp/viz-sccache";
            SCCACHE_CACHE_SIZE = "8G";
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER = "${pkgs.clang}/bin/clang";
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=mold";
            shellHook = ''
              export DATABASE_URL="sqlite:$PWD/target/sqlx-check.sqlite3"
              mkdir -p target
              rm -f "$PWD/target/sqlx-check.sqlite3"*
              sqlx database create
              sqlx migrate run --source crates/viz-server/migrations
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
