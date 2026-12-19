{
  description = "Bevy development tooling and isolated replication workspaces";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/8edc0c72e3a38faf5434e40d1f19431125fe4b30";
    flake-parts.url = "github:hercules-ci/flake-parts/31729ca8cbdb4fa927b34e5f4353e6a83f39e993";
    harbor-meta = {
      url = "git+https://github.com/caniko/harbor-meta.git?ref=trunk&rev=965d7b34db1be801ad3cf6240656859701b19064";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    harbor-rs = {
      url = "git+https://github.com/caniko/harbor-rs.git?ref=trunk&rev=d43ae828e6c33744f744b1d84df8e632c6cee4a9";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.flake-parts.follows = "flake-parts";
      inputs.harbor-meta.follows = "harbor-meta";
      inputs.harbor-android.follows = "harbor-android";
    };
    harbor-android = {
      url = "github:caniko/harbor-android/a4b71bd276b7bf087d60d95e1bcaee400864d3cb";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.harbor-meta.follows = "harbor-meta";
    };
  };

  outputs = inputs @ {
    flake-parts,
    harbor-rs,
    harbor-meta,
    harbor-android,
    ...
  }:
    flake-parts.lib.mkFlake {inherit inputs;} {
      imports = [flake-parts.flakeModules.partitions];
      systems = ["x86_64-linux" "aarch64-linux"];

      flake.lib = import ./nix/lib {inherit harbor-rs harbor-meta harbor-android;};
      flake.nixosModules = import ./nix/modules;
      flake.templates = rec {
        game = {
          path = ./templates/game;
          description = "Stock Bevy 2D game starter";
          welcomeText = ''
            Enter `nix develop`, then run `cargo run --bin harbor-game`.
            Run `cargo test --workspace` and `cargo run -p xtask -- doctor patches` to verify the starter.
          '';
        };
        multiplayer = {
          path = ./templates/multiplayer;
          description = "Veritasium Bevy equal-peer multiplayer starter";
          welcomeText = ''
            Enter `nix develop`, then run `cargo run --bin harbor-multiplayer` for the in-process demo.
            Run `cargo test --workspace` and `cargo run -p xtask -- doctor patches` to verify the starter.
          '';
        };
        default = game;
      };
      partitions.dev = {
        extraInputsFlake = ./nix;
        module = ./nix/dev-partition.nix;
      };
      partitionedAttrs = {
        checks = "dev";
        devShells = "dev";
        formatter = "dev";
      };
    };
}
