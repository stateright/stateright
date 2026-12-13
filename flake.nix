{
  description = "Stateright model checker";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # 26.05 is the last Nixpkgs release supporting Intel Macs.
    nixpkgs-intel-mac.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = {
    nixpkgs,
    nixpkgs-intel-mac,
    rust-overlay,
    ...
  }: let
    packagesFor = system:
      if system == "x86_64-darwin"
      then nixpkgs-intel-mac.legacyPackages.${system}
      else nixpkgs.legacyPackages.${system};
    forEachSystem = nixpkgs.lib.genAttrs [
      "aarch64-darwin"
      "aarch64-linux"
      "x86_64-darwin"
      "x86_64-linux"
    ];
  in {
    formatter = forEachSystem (system: (packagesFor system).alejandra);

    devShells = forEachSystem (system: let
      pkgs = packagesFor system;
      rust = rust-overlay.lib.mkRustBin {} pkgs;
      toolchain = rust.stable.latest.minimal.override {
        extensions = ["clippy" "rustfmt" "rust-src" "rust-analyzer"];
      };
    in {
      default = pkgs.mkShell {
        packages = [toolchain];
        RUST_SRC_PATH = "${toolchain}/lib/rustlib/src/rust/library";
      };
    });
  };
}
