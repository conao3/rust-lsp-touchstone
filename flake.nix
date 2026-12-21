{
  description = "A strict LSP client, server and checking proxy for testing Language Server Protocol implementations";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    treefmt-nix.url = "github:numtide/treefmt-nix";
    lean-rs.url = "github:conao3/lean-rs/v0.5.0?dir=Rust";
    lean-rs.inputs.nixpkgs.follows = "nixpkgs";
    leankeel = {
      url = "github:conao3/rust-leankeel/a5815bf6a1432902444e14514e26b9421ea0a1f0";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    inputs@{ flake-parts, ... }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [
        "x86_64-linux"
        "aarch64-darwin"
      ];

      imports = [ inputs.treefmt-nix.flakeModule ];

      perSystem =
        {
          config,
          pkgs,
          inputs',
          system,
          ...
        }:
        {
          packages.default = pkgs.rustPlatform.buildRustPackage {
            pname = "lsp-touchstone";
            version = "0.1.1";
            src = pkgs.lib.cleanSource ./.;
            cargoLock.lockFile = ./Cargo.lock;
            meta = {
              description = "A strict LSP client, server and checking proxy for testing Language Server Protocol implementations";
              homepage = "https://github.com/conao3/rust-lsp-touchstone";
              license = pkgs.lib.licenses.asl20;
              mainProgram = "lsp-touchstone";
              platforms = pkgs.lib.platforms.unix;
            };
          };

          devShells.default = pkgs.mkShell {
            packages =
              (with pkgs; [
                cargo
                clippy
                gnumake
                jq
                lean4
                rust-analyzer
                rustc
                rustfmt
              ])
              ++ [
                inputs'.lean-rs.packages.lean-rust
                inputs.leankeel.packages.${system}.default
              ];
          };

          devShells.editors = pkgs.mkShell {
            inputsFrom = [ config.devShells.default ];
            packages = with pkgs; [
              (emacs-nox.pkgs.withPackages (epkgs: [ epkgs.lsp-mode ]))
              helix
              neovim
              nodejs
              tmux
              vscodium
              xvfb-run
            ];
          };

          treefmt.programs = {
            nixfmt.enable = true;
            rustfmt.enable = true;
          };
        };
    };
}
