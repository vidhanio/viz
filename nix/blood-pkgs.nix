# Upstream Blood workspace packages staged from `blood-src` into gitignored `pkg/*`
# while Blood cannot compile `ui` as a fetched dep on Linux (anomalyco/blood#229).
let
  names = [
    "abi"
    "ansi"
    "color"
    "fuzzy"
    "gpu"
    "html"
    "http"
    "image"
    "md"
    "mermaid"
    "motion"
    "pty"
    "regex"
    "schedule"
    "svg"
    "terminal"
    "tls"
    "tui"
    "ui"
    "verify"
    "vt"
    "xml"
  ];
  rev = builtins.hashString "sha256" (builtins.concatStringsSep "," names);
in
{
  inherit names rev;
  stageCmd =
    blood-src: dst:
    let
      rmTargets = builtins.concatStringsSep " " (map (n: ''"${dst}/${n}"'') names);
      srcs = builtins.concatStringsSep " " (map (n: ''"${blood-src}/pkg/${n}"'') names);
    in
    ''
      rm -rf ${rmTargets}
      mkdir -p "${dst}"
      cp -r --no-preserve=mode ${srcs} "${dst}/"
      rm -f "${dst}/ui/app/guide_tests.blood"
    '';
}
