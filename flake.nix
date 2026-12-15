{
  description = "t2code, a small terminal coding agent harness";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "t2code";
            version = "0.1.0";
            src = pkgs.lib.fileset.toSource {
              root = ./.;
              fileset = pkgs.lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./main
                ./config
                ./harness
                ./harness-acp
                ./harness-antigravity
                ./harness-claude-code
                ./harness-codex
                ./harness-dsh
                ./harness-command-code
                ./harness-hermes
                ./harness-mistral-vibe
                ./harness-omp
                ./harness-opencode
                ./app
                ./tui
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.makeWrapper
            ];
            nativeCheckInputs = [ pkgs.git ];
            buildInputs = [ pkgs.oniguruma ];
            postFixup = ''
              wrapProgram "$out/bin/t2code" \
                --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.git ]}
            '';
            cargoBuildFlags = [
              "-p"
              "t2code"
            ];
            cargoTestFlags = [ "--workspace" ];
            meta.mainProgram = "t2code";
          };
        }
      );

      apps = forAllSystems (
        system:
        let
          package = self.packages.${system}.default;
        in
        {
          default = {
            type = "app";
            program = nixpkgs.lib.getExe package;
          };
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.cargo
              pkgs.clippy
              pkgs.git
              pkgs.nixfmt
              pkgs.rustc
              pkgs.rustfmt
            ];
          };
        }
      );
    };
}
