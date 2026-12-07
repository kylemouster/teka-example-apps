{ callPackage, teka }:
callPackage ../../shared/firefox/firefox-wayland-app.nix {
  inherit teka;
  imports = [ ./configuration.nix ];
}
