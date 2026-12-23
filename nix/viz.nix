{
  lib,
  buildBloodApplication,
  git,
  makeWrapper,
  tzdata,
}:
buildBloodApplication {
  pname = "viz";
  version = "0.2.0";
  entry = "viz.main";
  bloodBuildFlags = [ "--release" ];
  depsHash = "sha256-AJH6ZydyUp793y+hoj6LdQsqxzJ1iEQ2siB5ehDKP9w=";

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

  nativeBuildInputs = [ makeWrapper ];
  nativeCheckInputs = [ git ];

  # Blood's time package looks in /usr/share/zoneinfo and the sandbox has no system zones.
  postPatch = ''
    substituteInPlace src/timer/timer_tests.blood \
      --replace-fail /etc/zoneinfo ${tzdata}/share/zoneinfo
  '';

  postInstall = ''
    wrapProgram $out/bin/viz --suffix PATH : "${lib.makeBinPath [ git ]}"
  '';

  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    export VIZ_DIR="$TMPDIR/try"
    mkdir -m 700 "$VIZ_DIR"
    printf '[harnesses.test]\ncommand = ["test"]\n' > "$VIZ_DIR/config.toml"
    "$out/bin/viz" serve &
    daemon=$!
    trap 'kill "$daemon" 2>/dev/null || true' EXIT
    for i in {1..100}; do
      if [ -S "$VIZ_DIR/viz.sock" ]; then break; fi
      sleep 0.05
    done
    "$out/bin/viz" new smoke
    "$out/bin/viz" threads | grep -w smoke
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
