{
  description = "MoQT development environment";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay.url = "github:oxalica/rust-overlay";
  };

  outputs =
    {
      nixpkgs,
      flake-utils,
      rust-overlay,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs {
          inherit system overlays;
        };

        rustToolchain = pkgs.rust-bin.stable."1.100.0".minimal.override {
          extensions = [
            "clippy"
            "rustfmt"
            "rust-src"
          ];
          targets = [ "wasm32-unknown-unknown" ];
        };

        darwinPackages = pkgs.lib.optionals pkgs.stdenv.isDarwin (
          with pkgs;
          [ libiconv ]
        );
      in
      {
        devShells.default = pkgs.mkShell {
          packages =
            with pkgs;
            [
              rustToolchain

              clang
              ffmpeg
              gnumake
              gst_all_1.gst-libav
              gst_all_1.gst-plugins-bad
              gst_all_1.gst-plugins-base
              gst_all_1.gst-plugins-good
              gst_all_1.gst-plugins-ugly
              gst_all_1.gstreamer
              libclang
              nodejs_24
              pkg-config
              uv
              wasm-pack
            ]
            ++ darwinPackages;

          LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
        };
      }
    );
}
