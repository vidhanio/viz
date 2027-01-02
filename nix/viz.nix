{
  lib,
  buildBloodPackage,
  makeWrapper,
  git,
  openssh,
  systemd,
}:
let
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
  nativeCheckInputs = [ git ];

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../package.blood
      ../package.lock
      ../workspace.blood
      ../pkg
      ../src
      ../tools/lab
    ];
  };

  postInstall = ''
    wrapProgram "$out/bin/viz" --prefix PATH : "${runtimePath}"
  '';

  extraTestFlags = [
    "--skip-tag"
    "process"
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
