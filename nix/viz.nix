{
  lib,
  stdenv,
  blood-src,
  blood-ui,
  buildBloodPackage,
  git,
  installShellFiles,
  makeWrapper,
  procps,
  tzdata,
}:
let
  blood-pkgs = import ./blood-pkgs.nix;
in
buildBloodPackage {
  pname = "viz";
  version = "0.2.0";
  entry = "viz.main";

  buildInputs = [ blood-ui ];
  extraTestFlags = [
    "--all-reaching"
    "viz"
    "acp"
    "discord"
    "systemd"
  ];

  postUnpack = ''
    ${blood-pkgs.stageCmd blood-src "$sourceRoot/vendor"}
  '';

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../package.blood
      ../package.lock
      ../workspace.blood
      ../assets/viz.desktop
      ../assets/viz.svg
      ../assets/brands
      ../assets/icons
      (lib.fileset.fileFilter (file: file.hasExt "blood") ../pkg)
      ../scenes
      ../src
      (lib.fileset.fileFilter (file: file.hasExt "blood") ../tools)
    ];
  };

  nativeBuildInputs = [
    installShellFiles
    makeWrapper
  ];
  nativeCheckInputs = [
    git
    procps
  ];

  # Blood's time package looks in /usr/share/zoneinfo and the sandbox has no system zones. Not in `postPatch`, or any
  # change to the source would fetch the packages again.
  preCheck = ''
    substituteInPlace src/timer/timer_tests.blood \
      --replace-fail /etc/zoneinfo ${tzdata}/share/zoneinfo
  '';

  postInstall =
    lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
      installShellCompletion --cmd viz \
        --bash <($out/bin/viz completions bash) \
        --zsh <($out/bin/viz completions zsh) \
        --fish <($out/bin/viz completions fish) \
        --nushell <($out/bin/viz completions nushell)
    ''
    + ''
      wrapProgram $out/bin/viz --suffix PATH : "${
        lib.makeBinPath [
          git
          # `ps` tells what is left of a Git operation that was cut short.
          procps
        ]
      }"
      install -Dm644 assets/viz.svg "$out/share/icons/hicolor/scalable/apps/viz.svg"
      install -Dm644 assets/viz.desktop "$out/share/applications/viz.desktop"
      substituteInPlace "$out/share/applications/viz.desktop" \
        --replace-fail "Exec=viz desktop" "Exec=$out/bin/viz desktop"
    '';

  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    export VIZ_STATE="$TMPDIR/try"
    export VIZ_CONFIG="$TMPDIR/try/config.toml"
    mkdir -m 700 "$VIZ_STATE"
    printf 'usage = false\n[harnesses.test]\ncommand = ["test"]\n' > "$VIZ_CONFIG"
    viz=$out/bin/viz
    serve() {
      "$viz" serve &
      daemon=$!
      for i in {1..100}; do
        if "$viz" threads; then return; fi
        sleep 0.05
      done
      return 1
    }
    trap 'kill "$daemon" 2>/dev/null || true' EXIT
    serve
    "$viz" new smoke
    if "$viz" serve; then exit 1; fi
    kill -KILL "$daemon"
    wait "$daemon" || true
    if "$viz" threads; then exit 1; fi
    serve
    "$viz" threads | grep -w smoke
    kill "$daemon"
    wait "$daemon"
    trap - EXIT
    runHook postInstallCheck
  '';

  meta = {
    description = "Persistent terminal workspace for coding agents";
    homepage = "https://github.com/vidhanio/viz";
  };
}
