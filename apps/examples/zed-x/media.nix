{ lib, pkgs }:
let
  inherit (pkgs.gst_all_1)
    gstreamer
    gst-plugins-base
    gst-plugins-good
    gst-plugins-bad
    gst-plugins-ugly
    ;
  # Include only the plugins needed for encoding, WebRTC and recording.
  gstPlugin =
    package: plugins: extraInputs:
    package.overrideAttrs (_: {
      buildInputs = [ gst-plugins-base ] ++ extraInputs;
      mesonFlags = [ "-Dauto_features=disabled" ] ++ map (plugin: "-D${plugin}=enabled") plugins;
    });
  gstBad =
    gstPlugin gst-plugins-bad
      [
        "dtls"
        "gdp"
        "sctp"
        "srtp"
        "videoparsers"
        "webrtc"
      ]
      [
        pkgs.libnice
        pkgs.openssl
        pkgs.srtp
        pkgs.usrsctp
      ];
  gstPluginPath = lib.makeSearchPathOutput "lib" "lib/gstreamer-1.0" [
    gstreamer
    gst-plugins-base
    gstBad
    pkgs.libnice
    (gstPlugin gst-plugins-good
      [
        "debugutils"
        "matroska"
        "rtp"
        "rtpmanager"
      ]
      [
        pkgs.libGL
        pkgs.libx11
        pkgs.libxcb
        pkgs.ncurses
        pkgs.wayland
        pkgs.zlib
      ]
    )
    # The Orin Nano has no NVENC.
    (gstPlugin gst-plugins-ugly
      [
        "gpl"
        "x264"
      ]
      [ pkgs.x264 ]
    )
  ];
  # Link against the host ABI without packaging NVIDIA's runtime in the app.
  inherit (pkgs.nvidia-jetpack7) debs defaultSomDebRepo;
  inherit (debs.${defaultSomDebRepo}) nvidia-l4t-camera nvidia-l4t-multimedia-utils;
  nativeMedia = pkgs.stdenv.mkDerivation {
    pname = "zed-x-native-media";
    version = "0.1.0";
    src = lib.fileset.toSource {
      root = ./.;
      fileset = lib.fileset.unions [
        ./media-process.h
        ./native
        ./webrtc
      ];
    };
    nativeBuildInputs = [
      pkgs.pkg-config
      pkgs.buildPackages.dpkg
    ];
    buildInputs = [
      gstreamer
      gst-plugins-base
      gstBad
      pkgs.libglvnd
    ];
    dontConfigure = true;
    buildPhase = ''
      runHook preBuild
      dpkg-deb --fsys-tarfile ${debs.common.nvidia-l4t-jetson-multimedia-api.src} | tar xf - --strip-components=4 \
        ./usr/src/jetson_multimedia_api/include/nvbufsurface.h \
        ./usr/src/jetson_multimedia_api/include/EGL \
        ./usr/src/jetson_multimedia_api/include/KHR \
        ./usr/src/jetson_multimedia_api/argus/include/Argus
      dpkg-deb --fsys-tarfile ${nvidia-l4t-camera.src} | tar xf - --strip-components=5 \
        ./usr/lib/aarch64-linux-gnu/nvidia/libnvargus_socketclient.so
      dpkg-deb --fsys-tarfile ${nvidia-l4t-multimedia-utils.src} | tar xf - --strip-components=5 \
        ./usr/lib/aarch64-linux-gnu/nvidia/libnvbufsurface.so.1.0.0
      $CXX -std=c++17 -O2 -Wall -Wextra -Werror -Iinclude -Iargus/include \
        native/argus.cpp -o zed-x-argus $("$PKG_CONFIG" --cflags --libs gstreamer-app-1.0 gstreamer-video-1.0) \
        -Wl,--allow-shlib-undefined -L. -lnvargus_socketclient -l:libnvbufsurface.so.1.0.0 -lEGL

      $CC -std=c11 -O2 -Wall -Wextra -Werror webrtc/adapter.c -o zed-x-rtc \
        $("$PKG_CONFIG" --cflags --libs gstreamer-webrtc-1.0 gstreamer-sdp-1.0 gstreamer-rtp-1.0)
      runHook postBuild
    '';
    installPhase = ''
      runHook preInstall
      install -Dm755 -t "$out/bin" zed-x-argus zed-x-rtc
      runHook postInstall
    '';
  };
in
{
  inherit gstPluginPath gstreamer nativeMedia;
}
