{
  description = "ffmpeg-http dev shell";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { nixpkgs, ... }:
    let
      systems = [
        "aarch64-darwin"
        "x86_64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      devShells = forAllSystems (pkgs: {
        # NoCC: C code and linking use the system compiler (Xcode's on macOS).
        default = pkgs.mkShellNoCC {
          packages = with pkgs; [
            cargo
            clippy
            kache
            rustc
            rustfmt
          ];
          RUSTC_WRAPPER = "${pkgs.kache}/bin/kache";
        };
      });
    };
}
