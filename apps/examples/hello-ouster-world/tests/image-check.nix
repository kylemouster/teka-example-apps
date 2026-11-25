{ pkgs, imageVersion }:
let
  inherit (pkgs.lib.importJSON ../manifest.json) id;
in
''
  extract() {
    ${pkgs.erofs-utils}/bin/dump.erofs --offset="$root_offset" --cat --path="$1" "$raw"
  }

  extract usr/lib/systemd/system/${id}.service >api
  extract usr/lib/systemd/system/${id}-display.service >display
  api_script=$(sed -n 's/^ExecStart=//p' api)
  extract "''${api_script#/}" >api-launcher
  test -s api-launcher
  hdmi_exe=$(sed -n 's#^ExecStart=\(/nix/store/[^ ]*/bin/hdmi-mirror\) /run/${id}$#\1#p' display)
  extract "''${hdmi_exe#/}" >hdmi-mirror
  test -s hdmi-mirror
  for unit in api display; do
    grep -qxF 'WantedBy=teka-apps.target' "$unit"
  done
  grep -qxF 'NetworkNamespacePath=/proc/1/ns/net' api
  grep -qxF 'BindPaths=/srv' api
  grep -qxF 'RuntimeDirectory=${id}' api
  grep -qxF 'X-Teka-PortableGPU=cuda' api
  grep -qxF 'Type=notify' api
  grep -qE '^After=(.* )?teka-manager\.target( |$)' api
  grep -qxF 'EnvironmentFile=-/etc/teka/wlroots.env' api
  grep -qxF 'X-Teka-PortableDisplayOnly=yes' display
  grep -qxF 'X-Teka-PortableGPU=wayland' display
  grep -qxF 'BindReadOnlyPaths=/run/${id}' display
  grep -qxE 'Environment="?LIBSEAT_BACKEND=seatd"?$' display
  grep -qxF 'PartOf=${id}.service' display
  grep -qxF 'Requires=${id}.service' display
  grep -qE '^After=(.* )?seatd\.service( |$)' display
  grep -qxF 'EnvironmentFile=/etc/teka/wlroots.env' display
  grep -qF 'teka-portable-check-vulkan-icds' display

  renderer=$(sed -n 's/^    \(\/nix\/store\/[^ ]*-run-wayland\.sh\.in\)$/\1/p' api-launcher)
  extract "''${renderer#/}" >renderer
  grep -qxF 'export WLR_BACKENDS=headless' renderer
  startup=$(sed -n 's/^exec .*\/bin\/cage -- \(\/nix\/store\/[^ ]*\) .*/\1/p' renderer)
  viz=$(extract "''${startup#/}" | sed -n 's/^  \(\/nix\/store\/[^ ]*\) || true$/\1/p')
  extract "''${viz#/}" >viz.sh
  grep -Fx 'export GLFW_WAYLAND_APP_ID=hello-ouster-world' viz.sh
  viewer=$(sed -n 's/.*\/bin\/python3 \([^ ]*\) "\$@"/\1/p' viz.sh)
  extract "''${viewer#/}" >viewer.py
  cmp viewer.py ${../viewer.py}

  ${pkgs.erofs-utils}/bin/dump.erofs --offset="$root_offset" --ls --path=/nix/store "$raw" >image-store
  grep -qE -- '-cage-(aarch64-unknown-linux-gnu-)?[0-9]' image-store
  if grep -qE -- '-(sway(-unwrapped)?|swaybg|libdecor|gtk\+3)-' image-store; then
    exit 1
  fi

  extract usr/lib/teka/app/manifest.json | ${pkgs.jq}/bin/jq -e '
    .id == "${id}" and .version == "${imageVersion}" and
    .portable.displayService and .portable.gpu == "wayland"
  '
  extract usr/lib/teka/app/web/display.html | cmp ${../web/display.html} -
  extract usr/lib/teka/app/web/display.js >display.js
  cmp display.js ${../web/display.js}
  for name in app-api.js xterm.js xterm.css xterm-addon-fit.js; do
    extract "usr/lib/teka/app/web/$name" >asset
    test -s asset
  done
''
