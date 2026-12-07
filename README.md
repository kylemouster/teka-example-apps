# Teka Example Apps

[![license](https://img.shields.io/github/license/ouster-lidar/teka-sdk)](LICENSE)
[![guides](https://img.shields.io/badge/docs-guides-informational)](https://teka.docs.buildwithfern.com/)

Example apps for Teka devices (for example a ZED Box). The apps build with the [Teka SDK](https://github.com/ouster-lidar/teka-sdk) and deploy with the `teka` CLI.

## Start here

- **Recommended demo:** [`hello-ouster-world`](apps/examples/hello-ouster-world/README.md) opens OSF files or a live sensor with the Ouster SDK, and supports browser display and recording.
- [`hello-world`](apps/examples/hello-world/README.md) is a minimal oneshot smoke test.
- [`hello-webui`](apps/examples/hello-webui/README.md) is a static web UI with no backend.

`teka app init --example NAME` starts a standalone project from `hello-world`, `hello-webui`, or `hello-ouster-world`.
Browse [all examples](apps/examples/); each app has its own README. See [App examples](docs/app-examples.md) for an overview.

## Build and deploy

Install the `teka` CLI from the [Teka SDK](https://github.com/ouster-lidar/teka-sdk#quick-start), then select your device once:

```sh
teka box select
```

From the repository root, list, build, and deploy the example apps by ID:

```sh
teka app list
teka app build hello-webui
teka app deploy hello-webui
```

Build defaults to `aarch64`. Use `--arch x86_64` for an x86_64 box. Nix substitutes cached outputs and builds on a cache miss.

The root flake locks the `teka-sdk` input. Run `nix flake update teka-sdk` to pick up SDK changes, or add `--override-input teka-sdk /path/to/teka-sdk` to Nix commands to test a local SDK checkout. Rust apps pin the `teka` crate in their own `Cargo.lock`; run `nix run .#update-cargo-lock` to update them all.

## Layout

| Path | Contents |
| ---- | -------- |
| [`apps/examples/`](apps/examples/) | Example apps, one directory per app |
| [`apps/shared/`](apps/shared/) | Nix helpers shared by several examples |
| [`apps/specs/`](apps/specs/) | Design notes for the Ouster viewer examples |
| [`apps/tests/`](apps/tests/) | Flake checks for the examples |
| [`docs/`](docs/) | Example app documentation |
