{
  lib,
  blood-src,
  buildBloodPackage,
}:
let
  blood-pkgs = import ./blood-pkgs.nix;
in
buildBloodPackage {
  pname = "viz";
  version = "0.2.0";
  entry = "viz.main";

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
  };
}
