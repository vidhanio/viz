# viz, built by the released Blood compiler.
{
  lib,
  stdenvNoCC,
  blood-bin,
  cacert,
  git,
  makeWrapper,
}:
let
  version = "0.2.0";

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

  # Blood fetches the packages in `package.lock`, and checks their hashes itself.
  packages = stdenvNoCC.mkDerivation {
    pname = "viz-blood-packages";
    inherit version;
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.fileFilter (
        file: file.hasExt "lock" || file.name == "package.blood" || file.name == "workspace.blood"
      ) ../.;
    };
    nativeBuildInputs = [
      blood-bin
      cacert
    ];
    buildPhase = ''
      export HOME=$TMPDIR XDG_CACHE_HOME=$TMPDIR/cache
      blood pkg fetch
    '';
    installPhase = "cp -r $TMPDIR/cache/blood/pkgs $out";
    dontFixup = true;
    outputHashMode = "recursive";
    outputHash = "sha256-J8d/AqeOTV3gCHSPgq/MDmqL+PZJVf4oOOIPMZySyW4=";
  };
in
stdenvNoCC.mkDerivation {
  pname = "viz";
  inherit version src;

  nativeBuildInputs = [
    blood-bin
    makeWrapper
  ];

  buildPhase = ''
    runHook preBuild
    export HOME=$TMPDIR XDG_CACHE_HOME=$TMPDIR/cache
    mkdir -p $XDG_CACHE_HOME/blood
    cp -r ${packages} $XDG_CACHE_HOME/blood/pkgs
    chmod -R u+w $XDG_CACHE_HOME/blood/pkgs
    blood build viz.main --release -o viz
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    install -Dm755 viz $out/bin/viz
    wrapProgram $out/bin/viz --suffix PATH : "${lib.makeBinPath [ git ]}"
    runHook postInstall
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

  passthru = { inherit packages; };

  meta = {
    description = "Persistent terminal workspace for coding agents";
    homepage = "https://github.com/vidhanio/viz";
    mainProgram = "viz";
    inherit (blood-bin.meta) platforms;
  };
}
