{
  self,
  teka-sdk,
  nixpkgs-unstable,
}:

let
  inherit (nixpkgs-unstable) lib;
in
lib.genAttrs (lib.attrNames teka-sdk.packages) (
  system:
  let
    pkgs = nixpkgs-unstable.legacyPackages.${system};
  in
  lib.optionalAttrs (lib.hasSuffix "-linux" system) (
    {
      hello-ouster-world-startup = pkgs.runCommand "hello-ouster-world-startup-check" { } ''
        ${pkgs.python3}/bin/python3 ${../examples/hello-ouster-world}/tests/startup.py
        touch "$out"
      '';
    }
    // import ./hello-world.nix {
      inherit nixpkgs-unstable system;
      example = import ./example.nix {
        inherit self teka-sdk;
        name = "hello-world";
      };
    }
  )
)
