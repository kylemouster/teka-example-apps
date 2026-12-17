{
  lib,
  pkgs,
  teka,
}:
let
  name = teka.appId;
  port = lib.removePrefix "http://127.0.0.1:" (lib.importJSON ./manifest.json).backend.upstream;
  rtcPorts = "49180-49183";
  inherit (pkgs.stdenv.hostPlatform) isAarch64;
  inherit (import ./media.nix { inherit lib pkgs; })
    gstPluginPath
    gstreamer
    nativeMedia
    ;
  program = teka.lib.buildRustApp { srcDir = ./.; };
  run = pkgs.writeShellScript "${name}-run" ''
    ${lib.optionalString isAarch64 ''
      if [ -d /run/teka-argus ]; then
        # libargus connects to this fixed path.
        ${lib.getExe' pkgs.coreutils "ln"} -sfn /run/teka-argus/argus_socket /tmp/argus_socket
        export PATH=${nativeMedia}/bin:${lib.getBin gstreamer}/bin:$PATH
        export ZED_X_RTC_PORTS=${rtcPorts}
        export GST_PLUGIN_SYSTEM_PATH_1_0="${gstPluginPath}"
        export GST_REGISTRY_1_0=/var/lib/${name}/gstreamer-registry.bin
      fi
    ''}
    exec ${lib.getExe teka.lib.tekaRunner} ${name} ${
      if isAarch64 then "udp ${rtcPorts}" else "tcp ${port}"
    } \
      ${lib.getExe program} --port ${port}
  '';
in
teka.lib.mkAppImage {
  services.main = {
    inherit program;
    runtime.managed = true;
    runtime.gpu = lib.mkIf isAarch64 "cuda";
    runtime.network = lib.mkIf isAarch64 "host";
    systemd.serviceConfig = {
      ExecStart = toString run;
      PrivateDevices = false;
      SupplementaryGroups = [ "video" ];
      NoNewPrivileges = true;
      CapabilityBoundingSet = [ "" ];
      ProtectSystem = "strict";
      ProtectHome = true;
      StateDirectory = name;
      StateDirectoryMode = "0700";
      SocketBindAllow = lib.mkIf isAarch64 [
        "ipv4:tcp:${port}"
        "udp:${rtcPorts}"
      ];
      SocketBindDeny = lib.mkIf isAarch64 "any";
      RuntimeDirectory = name;
      RuntimeDirectoryMode = "0700";
      BindReadOnlyPaths = [
        "-/sys/class/video4linux"
        "-/sys/bus/i2c/devices"
        "-/sys/devices"
        "-/sys/firmware/devicetree/base"
      ];
      Restart = "on-failure";
      RestartSec = 3;
      KillMode = "mixed";
      TimeoutStopSec = 12;
    };
  };
  image.packages = [
    (pkgs.linkFarm "${name}-files" {
      "${teka.appDir}/web" = ./web;
    })
    pkgs.teka-app-api-js
  ];
}
