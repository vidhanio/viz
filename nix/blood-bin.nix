# The official Blood release archive, unmodified; not built from source.
#
# The compiler hashes its own executable and refuses a `std-store` built for any
# other image, so patchelf (or launching it through ld.so) breaks every command
# that compiles. It runs untouched in an FHS environment instead.
{
  lib,
  stdenvNoCC,
  fetchzip,
  buildFHSEnv,
}:
let
  pname = "blood-bin";
  version = "0.0.19";
  sources = {
    x86_64-linux = {
      platform = "linux-x86_64";
      hash = "sha256-pqHExsDIC2uAEBxtxI4HM69WOargQMeqQazoISa1YC0=";
    };
    aarch64-linux = {
      platform = "linux-arm64";
      hash = "sha256-Wnq9E3GSRUsDPlFg00VlO6aIBdGUtoXtM0dYmTmNr0s=";
    };
  };
  inherit (stdenvNoCC.hostPlatform) system;
  source = sources.${system} or (throw "${pname}: no release archive for ${system}");

  release = fetchzip {
    name = "${pname}-release-${version}";
    url = "https://github.com/anomalyco/blood/releases/download/v${version}/blood-${version}-${source.platform}.tar.gz";
    stripRoot = false;
    inherit (source) hash;
  };
in
buildFHSEnv {
  inherit pname version;
  executableName = "blood";
  runScript = "${release}/blood";

  # Dev builds and tests need lld: GNU ld rejects the TLS references in Blood's
  # prebuilt std archive.
  targetPkgs = pkgs: [
    pkgs.git
    pkgs.llvmPackages.clang
    pkgs.llvmPackages.lld
    (lib.getLib pkgs.llvmPackages.libllvm)
  ];

  # Blood takes the first `clang` on PATH and calls lld itself, which only finds
  # the C runtime through this environment's clang, not a surrounding dev shell's.
  profile = ''
    export BLOOD_CC="''${BLOOD_CC:-/usr/bin/clang}"
  '';

  # Programs started by `blood run` and `blood test` should see the host's processes.
  unshareIpc = false;
  unsharePid = false;

  extraInstallCommands = ''
    mkdir -p "$out/share/licenses/${pname}"
    ln -s ${release}/share "$out/share/blood"
    ln -s ${release}/{LICENSE,THIRD-PARTY-NOTICES.md,UNICODE-LICENSE.txt} \
      "$out/share/licenses/${pname}/"
  '';

  passthru = { inherit release; };

  meta = {
    description = "Blood compiler and toolchain (official release binaries)";
    homepage = "https://github.com/anomalyco/blood";
    license = lib.licenses.mit;
    mainProgram = "blood";
    platforms = lib.attrNames sources;
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
  };
}
