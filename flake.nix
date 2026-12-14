{
  description = "hawk: process data with a short Lua program";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs: rec {
        hawk = pkgs.rustPlatform.buildRustPackage {
          pname = "hawk";
          version = (pkgs.lib.importTOML ./Cargo.toml).package.version;
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          # zstd-sys and libsqlite3-sys link the system libraries, found through pkg-config.
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.sqlite pkgs.zstd ];
          meta = {
            description = "Process data with a short Lua program";
            license = pkgs.lib.licenses.asl20;
            mainProgram = "hawk";
          };
        };
        default = hawk;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.hawk ];
          packages = with pkgs; [ clippy rustfmt rust-analyzer ];
        };
      });
    };
}
