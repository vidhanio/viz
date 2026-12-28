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
    cp -r --no-preserve=mode "${blood-src}"/pkg/{abi,ansi,color,fuzzy,gpu,html,http,md,motion,schedule,terminal,tls,tui,ui,verify} "$sourceRoot/pkg/"
    rm -f "$sourceRoot/pkg/ui/app/guide_tests.blood"
  '';

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../package.blood
      ../package.lock
      ../workspace.blood
      (lib.fileset.fileFilter (file: file.hasExt "blood") ../pkg)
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
    '';

  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    export VIZ_DIR="$TMPDIR/try"
    mkdir -m 700 "$VIZ_DIR"
    printf 'usage = false\n[harnesses.test]\ncommand = ["test"]\n' > "$VIZ_DIR/config.toml"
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
