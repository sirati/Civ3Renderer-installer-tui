# Civ3Renderer-installer-tui

Shared interactive Rust installer and updater TUI for [Civ3Renderer](https://github.com/sirati/Civ3Renderer).

Users normally start via [Civ3Renderer-installer](https://github.com/sirati/Civ3Renderer-installer), which ensures Podman/Docker is available, starts the `nixos/nix` container with SSH agent forwarding, and launches this TUI:

- If `/work/bin/civ3r-installer-tui` already exists inside the container, it takes over immediately, offers to repeat the previous installation with remembered choices, and checks for and compiles a newer TUI version seamlessly.
- On a first run inside a fresh container, `bootstrap-in-container.sh` displays a progress TUI while compiling this Rust binary, then `exec`s into it.
- Supports local installs (Windows bundle, Linux `.deb` or bundle, native macOS) and remote SSH installs (Windows, Linux, macOS) directly from inside the container using the forwarded SSH agent.

## Run directly with Nix

```sh
nix run github:sirati/Civ3Renderer-installer-tui -- --help
```
