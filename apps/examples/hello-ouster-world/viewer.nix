{
  teka,
  cacert,
  src,
  envPrefix,
  extraPythonFiles ? [ ],
  extraPythonPath ? [ ],
  extraEnvironment ? { },
  extraBindPaths ? [ ],
  swayReplacements ? { },
  cursorPath ? null,
  waitingLogo ? null,
  splitDisplay ? false,
  useKioskGlfw ? false,
  pkgs,
  lib,
  stdenv,
  bash,
  replaceVars,
  pkgsStatic,
  vulkan-loader,
  sway,
  wayland,
  glfw,
  libxkbcommon,
  libdecor,
  wtype,
  python3Packages,
  replaceVarsWith,
  runtimeShell,
}:
let
  name = teka.appId;
  display = teka.lib.wayland;
  inherit (pkgs) tekaOverlay;
  inherit (pkgs.buildPackages) xterm-web;
  pythonSrc = lib.fileset.toSource {
    root = src;
    fileset = lib.fileset.unions (
      map (file: src + "/${file}") [
        "viewer.py"
        "viz_utils.py"
        "source_config.py"
      ]
      ++ lib.optional splitDisplay (src + "/status_bar.py")
      ++ extraPythonFiles
    );
  };
  pythonPath = "${pythonSrc}" + lib.concatMapStrings (dir: ":${pythonSrc}/${dir}") extraPythonPath;

  ouster-sdk = if useKioskGlfw then python3Packages.ouster-sdk-kiosk else python3Packages.ouster-sdk;

  # Declare what the Python sources import directly; don't rely on
  # ouster-sdk's transitive dependencies (2.0.0 dropped Pillow).
  pythonEnv = tekaOverlay.python.withPackages (ps: [
    ouster-sdk
    ps.numpy
    ps.pillow
  ]);

  # The software fallback only needs jpegenc from gst-plugins-good.
  jpegPlugin = pkgs.runCommand "teka-gstreamer-jpeg" { } ''
    install -Dm755 ${lib.getLib pkgs.gst_all_1.gst-plugins-good}/lib/gstreamer-1.0/libgstjpeg.so \
      "$out/lib/gstreamer-1.0/libgstjpeg.so"
  '';

  generateCaptureProtocols = ''
    protocols=${pkgs.wayland-protocols}/share/wayland-protocols
    for protocol in \
      staging/ext-foreign-toplevel-list/ext-foreign-toplevel-list-v1 \
      staging/ext-image-capture-source/ext-image-capture-source-v1 \
      staging/ext-image-copy-capture/ext-image-copy-capture-v1 \
      stable/linux-dmabuf/linux-dmabuf-v1; do
      wayland-scanner client-header "$protocols/$protocol.xml" "''${protocol##*/}.h"
      wayland-scanner private-code "$protocols/$protocol.xml" "''${protocol##*/}.c"
    done
  '';

  hdmiMirror =
    pkgs.runCommandCC "${name}-hdmi-mirror"
      {
        nativeBuildInputs = [ pkgs.buildPackages.wayland-scanner ];
        buildInputs = [
          pkgs.libdrm
          pkgs.libgbm
          pkgs.seatd
          wayland
        ];
      }
      ''
        ${generateCaptureProtocols}
        mkdir -p "$out/bin"
        cp ${src + "/src/hdmi-kms.h"} hdmi-kms.h
        "$CC" -O2 -I. -I${lib.getDev pkgs.libdrm}/include/libdrm \
          ${src + "/src/hdmi-mirror.c"} ${src + "/src/hdmi-kms.c"} ./*.c \
          -lwayland-client -lgbm -ldrm -lseat -o "$out/bin/hdmi-mirror"
      '';

  enableDmabufProbe = splitDisplay && stdenv.hostPlatform.isAarch64 && pkgs ? nvidia-jetpack;
  dmabufProbe =
    pkgs.runCommandCC "${name}-cage-dmabuf-probe"
      {
        nativeBuildInputs = [
          pkgs.buildPackages.wayland-scanner
          pkgs.buildPackages.pkg-config
        ];
        buildInputs = [
          pkgs.libdrm
          pkgs.gst_all_1.gstreamer
          pkgs.gst_all_1.gst-plugins-base
          wayland
        ];
      }
      ''
        ${generateCaptureProtocols}
        mkdir -p "$out/bin"
        "$CC" -O2 -I. -I${lib.getDev pkgs.libdrm}/include/libdrm \
          -I${lib.getDev pkgs.nvidia-jetpack.l4t-multimedia}/include \
          $("$PKG_CONFIG" --cflags gstreamer-app-1.0) \
          ${src + "/src/cage-dmabuf-probe.c"} ./*.c \
          -lwayland-client $("$PKG_CONFIG" --libs gstreamer-app-1.0) -ldl \
          -o "$out/bin/${name}-cage-dmabuf-probe"
      '';

  # The NVIDIA userspace provides nvvidconv and nvjpegenc through the GPU profile.
  gstPluginSystemPath = lib.makeSearchPathOutput "lib" "lib/gstreamer-1.0" (
    with pkgs.gst_all_1;
    [
      gstreamer
      gst-plugins-base
      jpegPlugin
    ]
  );

  program = teka.lib.buildRustApp {
    srcDir = src;
    static = false;
    nativeBuildInputs = [ pkgs.buildPackages.pkg-config ];
    buildInputs = [
      jpegPlugin
      pkgs.gst_all_1.gstreamer
      pkgs.gst_all_1.gst-plugins-base
      pkgs.glib
      pkgs.wayland
    ];
  };

  apiCmd = replaceVarsWith {
    name = "${name}-api";
    src = ./scripts/api.sh.in;
    isExecutable = true;
    replacements = {
      inherit runtimeShell;
      inherit gstPluginSystemPath;
      binPath = lib.makeBinPath [
        pkgsStatic.busybox
        pkgs.kmod
      ];
      program = lib.getExe program;
    };
  };

  vizCmd = replaceVarsWith {
    name = "${name}-viz";
    src = ./scripts/viz.sh.in;
    isExecutable = true;
    replacements = {
      inherit runtimeShell;
      caBundlePath = "${cacert}/etc/ssl/certs/ca-bundle.crt";
      pythonEntrypoint = "${pythonSrc}/viewer.py";
      vizAppId = program.pname;
      waitingLogoSetup = lib.optionalString (
        waitingLogo != null
      ) "export ${envPrefix}_WAITING_LOGO=${waitingLogo}";
      inherit
        name
        pythonEnv
        pythonPath
        ;
    };
  };

  inherit (display) fontsConf;

  clientLd = lib.makeLibraryPath (
    [
      vulkan-loader
      wayland
      (if useKioskGlfw then pkgs.glfw-kiosk else glfw)
      libxkbcommon
      stdenv.cc.cc.lib
    ]
    ++ lib.optional (!useKioskGlfw) libdecor
  );

  swayStartup = replaceVarsWith {
    name = "${name}-sway-startup";
    src = ./scripts/sway-startup.sh.in;
    isExecutable = true;
    replacements = {
      inherit runtimeShell;
      inherit pythonEnv;
      inherit name vizCmd;
    };
  };

  swayConfig = replaceVars (src + "/config/sway.conf.in") (
    { inherit swayStartup; } // swayReplacements
  );

  kiosk = pkgs.cage-capture.overrideAttrs (old: {
    postPatch = old.postPatch + ''
      substituteInPlace output.c \
        --replace-fail 'if (!wl_list_empty(&wlr_output->modes)) {' \
        'if (strncmp(wlr_output->name, "HEADLESS-", 9) == 0) {
           wlr_output_state_set_custom_mode(&state, 1920, 1080, 60000);
         } else if (!wl_list_empty(&wlr_output->modes)) {'
    '';
  });

  clientPath = lib.makeBinPath (
    [
      pkgsStatic.busybox
      bash
      pythonEnv
      ouster-sdk
    ]
    ++ lib.optionals (!splitDisplay) [
      display.dbus
      sway
      wtype
    ]
  );

  mkRunLoop =
    { compositorCmd, backendSetup }:
    replaceVarsWith {
      src = ./run-wayland.sh.in;
      isExecutable = true;
      replacements = {
        bash = "${bash}";
        inherit
          backendSetup
          clientLd
          clientPath
          envPrefix
          name
          compositorCmd
          ;
        fontsSetup = lib.optionalString (!splitDisplay) "export FONTCONFIG_FILE=${fontsConf}";
        ldPreloadExport = display.mesaLlvmPreload;
        cursorSetup = lib.optionalString (cursorPath != null) ''
          export XCURSOR_PATH=${cursorPath}
          ${lib.optionalString splitDisplay "export XCURSOR_THEME=hidden"}
        '';
      };
    };

  vizLoop = pkgs.writeShellScript "${name}-viz-loop" ''
    while true; do
      ${vizCmd} || true
      ${pkgsStatic.busybox}/bin/sleep 2
    done
  '';
  runLoop = mkRunLoop {
    compositorCmd =
      if splitDisplay then
        "${lib.getExe kiosk} -- ${vizLoop}"
      else
        "dbus-run-session -- sway --unsupported-gpu --config ${swayConfig}";
    backendSetup =
      if splitDisplay then
        ''
          export WLR_BACKENDS=headless
          export WLR_HEADLESS_OUTPUTS=1
          if [[ -z "''${WLR_RENDER_DRM_DEVICE:-}" ]]; then
            for node in /dev/dri/renderD*; do
              [[ -c "$node" ]] || continue
              export WLR_RENDER_DRM_DEVICE="$node"
              break
            done
          fi
          if [[ -z "''${WLR_RENDER_DRM_DEVICE:-}" ]]; then
            export WLR_RENDERER=pixman
          fi
        ''
      else
        ''
          export WLR_BACKENDS=drm,headless,libinput
          export WLR_HEADLESS_OUTPUTS=1
        '';
  };

  mainWithRenderer = pkgs.writeShellScript "${name}-headless-main" ''
    (
      while true; do
        ${runLoop}
        ${pkgsStatic.busybox}/bin/sleep 2
      done
    ) &
    exec ${apiCmd}
  '';

  launchEnvironment = lib.optionalAttrs (!splitDisplay) {
    "${envPrefix}_VIZ" = "${runLoop}";
    "${envPrefix}_PATH" = clientPath;
    "${envPrefix}_SWAYMSG" = "${sway}/bin/swaymsg";
    "${envPrefix}_WTYPE" = lib.getExe wtype;
  };
in
teka.lib.mkAppImage {
  imports = [
    (import ./configuration.nix {
      inherit
        name
        envPrefix
        extraBindPaths
        extraEnvironment
        splitDisplay
        ;
    })
  ];

  services =
    lib.mapAttrs
      (_: execStart: {
        systemd.environment = launchEnvironment;
        systemd.serviceConfig.ExecStart = execStart;
      })
      {
        display = if splitDisplay then "${hdmiMirror}/bin/hdmi-mirror /run/${name}" else runLoop;
        main = if splitDisplay then mainWithRenderer else apiCmd;
      };

  image = {
    trimPackages = [
      pythonEnv
      tekaOverlay.numpy
      tekaOverlay.libimagequant
      tekaOverlay.isocodes
    ];
    packages = [
      (pkgs.writeTextDir "srv/recordings/.keep" "")
      (pkgs.linkFarm "${name}-web" { "${teka.appDir}/web" = src + "/web"; })
      (pkgs.buildPackages.linkFarm "xterm-assets" {
        "${teka.appDir}/web" = "${xterm-web}/share/xterm";
        "usr/share/licenses/xterm" = "${xterm-web}/share/licenses/xterm";
      })
      pkgs.teka-app-api-js
    ]
    ++ lib.optional enableDmabufProbe dmabufProbe;
  };
}
