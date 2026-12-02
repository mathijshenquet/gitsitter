{
  description = "gitsitter - Keep local branches in sync with remotes";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    let
      eachDefaultSystem = flake-utils.lib.eachDefaultSystem;
      mkPackage = pkgs: pkgs.rustPlatform.buildRustPackage {
        pname = "gitsitter";
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
        src = ./.;
        # The build sandbox has no .git, so hand build.rs the revision for `--version`.
        GIT_COMMIT_HASH = self.shortRev or self.dirtyShortRev or "unknown";
        cargoLock = {
          lockFile = ./Cargo.lock;
        };
        nativeBuildInputs = with pkgs; [
          pkg-config
          git
        ];
        buildInputs = with pkgs; [
          openssl
          libgit2
        ];
      };
    in
    eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
      in
      {
        packages.default = mkPackage pkgs;
        devShells.default = pkgs.mkShell {
          nativeBuildInputs = with pkgs; [
            cargo
            rustc
            clippy
            rustfmt
            pkg-config
            git
          ];
          buildInputs = with pkgs; [
            openssl
            libgit2
          ];
        };
      }) // {
        homeManagerModules.default = import ./nix/home-manager-module.nix { inherit self; };
      };
}
