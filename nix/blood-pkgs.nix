# Upstream Blood workspace packages staged from `blood-src` into gitignored `vendor/*`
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
      find "${dst}" -name package.blood -exec sed -i 's|"pkg/|"vendor/|g' {} +
      rm -f "${dst}/ui/app/guide_tests.blood"
    '';
in
{
  inherit names stageCmd;
  # Changes with anything the staging does, so that a tree staged another way is staged again.
  rev = builtins.hashString "sha256" (stageCmd "src" "vendor");
}
