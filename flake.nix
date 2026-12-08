{
  description = "Teka example apps";

  inputs = {
    jetpack.url = "github:anduril/jetpack-nixos";
    nixpkgs-unstable.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    teka-sdk.url = "github:ouster-lidar/teka-sdk/main";
  };

  outputs =
    {
      self,
      teka-sdk,
      nixpkgs-unstable,
      jetpack,
    }:
    let
      examples = import ./apps { inherit
          self
          teka-sdk
          nixpkgs-unstable
          jetpack
          ; };
    in
    {
      inherit (examples)
        teka
        packages
        checks
        apps
        ;

      templates = examples.templates // {
        default = examples.templates.hello-world;
      };
    };
}
