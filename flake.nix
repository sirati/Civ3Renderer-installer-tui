{
  description = "Shared interactive Rust installer TUI for Civ3Renderer";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" "x86_64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems f;
    in
    {
      packages = forAllSystems (system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          default = pkgs.runCommandCC "civ3r-installer-tui" {
            nativeBuildInputs = [ pkgs.rustc ];
          } ''
            mkdir -p "$out/bin"
            rustc --edition 2024 -O ${./src/main.rs} -o "$out/bin/civ3r-installer-tui"
          '';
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
