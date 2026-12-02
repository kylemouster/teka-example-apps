let
  root = ./.;
  entries = builtins.readDir root;
  appNames = builtins.filter (
    name: entries.${name} == "directory" && builtins.pathExists (appPath name + "/package.nix")
  ) (builtins.attrNames entries);
  appPath = name: root + "/${name}";
  apps = map (
    name:
    let
      package = appPath name + "/package.nix";
      check = appPath name + "/tests/image-check.nix";
    in
    { inherit package; } // (if builtins.pathExists check then { imageCheck = import check; } else { })
  ) appNames;
  templateApps = builtins.filter (name: builtins.pathExists (appPath name + "/flake.nix")) appNames;
  cargoApps = builtins.filter (name: builtins.pathExists (appPath name + "/Cargo.toml")) appNames;
in
{
  inherit apps;
  templates = builtins.listToAttrs (
    map (name: {
      inherit name;
      value = {
        path = appPath name;
        description = "${name} Teka app";
      };
    }) templateApps
  );
  cargoDirs = map (name: "apps/examples/${name}") cargoApps;
}
