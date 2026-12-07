{
  description = "Teka example apps";

  inputs = {
    teka-sdk.url = "github:ouster-lidar/teka-sdk/main";
    jetpack.url = "github:anduril/jetpack-nixos";
  };

  outputs =
    {
      self,
      teka-sdk,
      jetpack,
    }:
    let
      examples = import ./apps { inherit self teka-sdk jetpack; };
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
