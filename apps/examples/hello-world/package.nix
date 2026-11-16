{
  lib,
  pkgs,
  teka,
}:
let
  staticPkgs = pkgs.pkgsStatic;
in
teka.lib.mkAppImage {
  services.main = {
    program =
      staticPkgs.runCommand "hello-world"
        {
          nativeBuildInputs = [
            staticPkgs.stdenv.cc
          ];
          NIX_DONT_SET_RPATH = 1;
          NIX_NO_SELF_RPATH = 1;
          meta.mainProgram = "hello-world";
        }
        ''
          mkdir -p "$out/bin"
          # Native-input splicing would replace the cross compiler's target sysroot.
          ${staticPkgs.buildPackages.rustc}/bin/rustc --crate-name hello_world --target ${staticPkgs.stdenv.hostPlatform.rust.rustcTarget} \
            -C linker=${staticPkgs.stdenv.cc.targetPrefix}cc -C strip=symbols -O ${./hello-world.rs} -o "$out/bin/hello-world"
        '';
    systemd.serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = lib.mkDefault true;
    };
  };
}
