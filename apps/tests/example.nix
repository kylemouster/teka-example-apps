{
  self,
  teka-sdk,
  name,
}:

let
  source = builtins.path {
    path = self.templates.${name}.path;
    name = "${name}-source";
  };
  outputs = (import (source + "/flake.nix")).outputs {
    self = outputs // {
      outPath = source;
    };
    inherit teka-sdk;
  };
in
assert builtins.hasAttr name outputs.teka.apps;
{
  inherit source outputs;
}
