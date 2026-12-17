# ZED X

This pre-release app displays live feeds from ZED X GMSL2 cameras and records them to a downloadable MKV in Mission Control.

Live capture requires an ARM64 ZED Box Mini running Teka OS with the GMSL2 camera drivers and device tree, and the NVIDIA Argus service available at `/run/teka-argus/argus_socket`.

From the repository root, with your Teka box selected:

```sh
teka app build teka-zed-x
teka app deploy teka-zed-x
```
