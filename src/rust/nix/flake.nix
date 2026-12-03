{
  # The OpenSwarm Firecracker guest drives, built without Docker (src/docs/GUEST_IMAGES_NIX.md).
  #   nix build .#guest-x86_64 .#world-x86_64      (from this directory; or 'path:<checkout>?dir=src/rust/nix#...')
  # Each image output holds <name>.ext4 (mode 0444), <name>.ext4.sha256, launches.json and inputs.json, the same
  # shape scripts/build-guest.sh + build-rootfs.sh write. Every input is locked in flake.lock or pinned by hash here.
  description = "OpenSwarm guest drives (agent and world) for Firecracker";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
  };

  outputs = { self, nixpkgs, rust-overlay, crane }:
    let
      forSystem = system: import ./packages.nix {
        inherit nixpkgs rust-overlay crane system;
        # src/rust, the cargo workspace and the SDK; flake.nix sits in src/rust/nix.
        src = ./..;
      };
    in {
      packages.x86_64-linux = forSystem "x86_64-linux";
      # Not a gate for x86_64 (GUEST_IMAGES_NIX.md); built when an aarch64 builder is available.
      packages.aarch64-linux = forSystem "aarch64-linux";
    };
}
