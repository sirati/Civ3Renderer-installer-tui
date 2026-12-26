{
  description = "Shared interactive Rust installer TUI for Civ3Renderer";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # Intel macOS remains supported via the 26.05 Darwin branch.
    nixpkgs-darwin.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";
  };

  outputs = { self, nixpkgs, nixpkgs-darwin }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" "x86_64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems f;
    in
    {
      packages = forAllSystems (system:
        let
          pkgs = import (if system == "x86_64-darwin" then nixpkgs-darwin else nixpkgs) { inherit system; };
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "civ3r-installer-tui";
            version = "0.1.0";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
          };
        });

      apps = forAllSystems (system: {
        default = {
          type = "app";
          meta.description = "Interactive installer and updater TUI for Civ3Renderer";
          program = "${self.packages.${system}.default}/bin/civ3r-installer-tui";
        };
      });
    };
}
