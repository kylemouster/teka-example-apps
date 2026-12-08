{
  description = "hello-ouster-world Teka app";

  inputs = {
    teka-sdk.url = "github:ouster-lidar/teka-sdk/main";
    nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs =
    {
      self,
      teka-sdk,
      nixpkgs-unstable,
      ...
    }:
    teka-sdk.lib.mkAppOutputs {
      inherit self;
      nixpkgs = nixpkgs-unstable;
      apps = [
        {
          package = ./package.nix;
          imageCheck = import ./tests/image-check.nix;
        }
      ];
    }
    // {
      apps = builtins.mapAttrs (
        system: _:
        let
          pkgs = nixpkgs-unstable.legacyPackages.${system};
        in
        {
          test = {
            type = "app";
            program = pkgs.lib.getExe (
              pkgs.callPackage ./tests {
                inherit (teka-sdk.packages.${system}) teka;
              }
            );
          };
        }
      ) teka-sdk.packages;
    };
}
