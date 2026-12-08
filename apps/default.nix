{
  self,
  teka-sdk,
  nixpkgs-unstable,
  jetpack,
}:

let
  inherit (nixpkgs-unstable) lib;
  catalog = import ./examples;
  builds = teka-sdk.lib.mkAppOutputs {
    inherit self;
    nixpkgs = nixpkgs-unstable;
    apps = catalog.apps;
    overlays = [
      jetpack.overlays.default
      (final: prev: {
        nvidia-jetpack = final.nvidia-jetpack7;
        cudaPackages = prev.cudaPackages_13_2;
      })
    ];
  };
in
{
  inherit (builds) packages teka;
  inherit (catalog) templates;
  checks = lib.recursiveUpdate builds.checks (import ./tests { inherit self teka-sdk nixpkgs-unstable; });
  apps = lib.genAttrs (lib.attrNames teka-sdk.packages) (
    system:
    let
      pkgs = nixpkgs-unstable.legacyPackages.${system};
    in
    {
      update-cargo-lock = {
        type = "app";
        program = lib.getExe (
          pkgs.writeShellApplication {
            name = "update-cargo-lock";
            runtimeInputs = [ pkgs.cargo ];
            text = ''
              for d in ${lib.escapeShellArgs catalog.cargoDirs}; do
                echo "updating $d/Cargo.lock"
                (cd "$d" && cargo update "$@")
              done
            '';
          }
        );
      };
    }
  );
}
