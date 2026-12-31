# Stage the test library from the same source as the compiler.
let
  stageCmd = blood-src: dst: ''
    mkdir -p "${dst}"
    rm -rf "${dst}/verify"
    cp -r --no-preserve=mode "${blood-src}/pkg/verify" "${dst}/verify"
  '';
in
{
  inherit stageCmd;
  rev = builtins.hashString "sha256" (stageCmd "src" "vendor");
}
