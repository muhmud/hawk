{
  description = "hawk: process data with a short Lua program";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
  };

  outputs = { self, nixpkgs, crane }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      build = pkgs:
        let
          craneLib = crane.mkLib pkgs;
          src = pkgs.lib.cleanSource ./.;
          common = {
            inherit src;
            strictDeps = true;
            # zstd-sys and libsqlite3-sys link the system libraries, found through pkg-config.
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.sqlite pkgs.zstd ];
            # Cargo.toml's shipped build; the dependencies are built with it too, to be reused.
            CARGO_PROFILE = "dist";
          };
          # The dependencies alone, built once and reused while only hawk's code changes.
          # NOTE: `mkDummySrc()` empties every Rust file, so the patched crates in vendor/
          # are put back whole; see vendor/README.md.
          cargoArtifacts = craneLib.buildDepsOnly (builtins.removeAttrs common [ "src" ] // {
            dummySrc = craneLib.mkDummySrc {
              inherit src;
              extraDummyScript = ''
                rm -rf $out/vendor
                cp -r ${./vendor} $out/vendor
              '';
            };
          });
        in
        craneLib.buildPackage (common // {
          inherit cargoArtifacts;
          # NOTE: the tests run in CI's `cargo test --release`, as under `dist` each test
          # binary would take minutes to link.
          doCheck = false;
          meta = {
            description = "Process data with a short Lua program";
            license = pkgs.lib.licenses.asl20;
            mainProgram = "hawk";
          };
        });
    in
    {
      packages = forAllSystems (pkgs: rec {
        hawk = build pkgs;
        default = hawk;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.hawk ];
          packages = with pkgs; [ cargo rustc clippy rustfmt rust-analyzer ];
        };
      });
    };
}
