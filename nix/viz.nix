{
  lib,
  blood-src,
  buildBloodPackage,
  makeWrapper,
  git,
  openssh,
  systemd,
}:
let
  blood-pkgs = import ./blood-pkgs.nix;
  runtimePath = lib.makeBinPath [
    git
    openssh
    systemd
  ];
in
buildBloodPackage {
  pname = "viz";
  version = "0.2.0";
  entry = "viz.main";

  nativeBuildInputs = [ makeWrapper ];

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../package.blood
      ../package.lock
      ../workspace.blood
      ../app
      ../pkg
      ../src
      ../tools/lab
    ];
  };

  postUnpack = ''
    ${blood-pkgs.stageCmd blood-src "$sourceRoot/vendor"}
  '';

  postInstall = ''
    wrapProgram "$out/bin/viz" --prefix PATH : "${runtimePath}"
  '';

  extraTestFlags = [
    "--skip-tag"
    "process"
    "app"
    "pkg"
    "src"
    "tools/lab"
  ];

  meta = {
    description = "Persistent workspace for coding agents";
    homepage = "https://github.com/vidhanio/viz";
    mainProgram = "viz";
  };
}
