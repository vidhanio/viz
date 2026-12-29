{
  lib,
  stdenv,
  blood-src,
  blood-ui,
  buildBloodPackage,
  git,
  installShellFiles,
  makeWrapper,
  mesa,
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
    # The sandbox has no GPU, so the desktop tests draw with Mesa's software Vulkan driver.
    export VK_DRIVER_FILES=${mesa}/share/vulkan/icd.d/lvp_icd.${stdenv.hostPlatform.uname.processor}.json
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

  meta = {
    description = "Persistent terminal workspace for coding agents";
    homepage = "https://github.com/vidhanio/viz";
  };
}
