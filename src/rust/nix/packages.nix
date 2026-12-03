# The guest binaries, the SDK wheel and the two guest drives for one system (flake.nix).
{ nixpkgs, rust-overlay, crane, system, src }:
let
  pkgs = import nixpkgs { inherit system; overlays = [ rust-overlay.overlays.default ]; };
  inherit (pkgs) lib;
  arch = { x86_64-linux = "x86_64"; aarch64-linux = "aarch64"; }.${system};
  muslTarget = "${arch}-unknown-linux-musl";

  # ---- swarm-init and swarm: static musl, Rust 1.94.1 (the repo's rust-toolchain.toml pin) -------------------
  toolchain = pkgs.rust-bin.stable."1.94.1".minimal.override { targets = [ muslTarget ]; };
  craneLib = (crane.mkLib pkgs).overrideToolchain (_: toolchain);
  cargoCommon = {
    # Cargo sources plus the files a crate embeds with include_str! (openswarm-proto's world-parameter catalog,
    # which lives with the SDK): cleanCargoSource alone dropped it and broke the guest build.
    src = lib.cleanSourceWith {
      inherit src;
      filter = path: type: (craneLib.filterCargoSources path type)
        || lib.hasSuffix "/py/openswarm/src/openswarm/param_schemas.json" path;
    };
    strictDeps = true;
    pname = "openswarm-guest-bins";
    version = "0.1.0";
    cargoExtraArgs = "--locked -p swarm-init -p swarm";
    CARGO_BUILD_TARGET = muslTarget;
    CARGO_BUILD_RUSTFLAGS = "-C target-feature=+crt-static";
    doCheck = false;
  };
  guestBins = craneLib.buildPackage (cargoCommon // {
    cargoArtifacts = craneLib.buildDepsOnly cargoCommon;
    nativeBuildInputs = [ pkgs.file ];
    # build-guest.sh's check: both binaries are statically linked.
    postInstall = ''
      for b in swarm-init swarm; do
        file "$out/bin/$b" | grep -qE 'statically linked|static-pie linked' || { echo "$b is not static" >&2; exit 1; }
      done
    '';
  });

  # ---- pinned upstream artifacts (the same URLs and sha256 values as guest/Dockerfile) --------------------------
  nanocodexGz = pkgs.fetchurl {
    url = "https://github.com/gakonst/nanocodex/releases/download/nightly-30b36413d7734c2b5946a8829a7c472d042807ee/nanocodex-x86_64-unknown-linux-gnu.gz";
    sha256 = "d51260fe47c2377848ae901b1e9bfceb7e6aa9c944a0e481d32e02eccbd397da";
  };
  nanocodexExeSha256 = "1edec6ab4f91df0f8497190b71bb58e9b706ef4c70318143084afc7ab7527869";
  pythonTgz = pkgs.fetchurl {
    url = "https://github.com/astral-sh/python-build-standalone/releases/download/20260807/cpython-3.12.13+20260807-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz";
    sha256 = "506191be3ee7bd190a8834dcdc1b3bc70aab50608deccc711935aa007239cabd";
  };
  pythonExeSha256 = "021044895e95be79dc2f110367607e684119afbc8ce75f6f0eec94844e0acec7";

  # ---- the world SDK wheel: hatchling 1.28.0 (the pyproject pin), SOURCE_DATE_EPOCH=315532800 -------------------
  hatchling128 = pkgs.python3Packages.hatchling.overridePythonAttrs (_: rec {
    version = "1.28.0";
    src = pkgs.fetchPypi {
      pname = "hatchling";
      inherit version;
      hash = "sha256-TVCwKuzmiSuM0LPObILLIYWU0+xYNtvedb9BohqwBMg=";
    };
  });
  buildPython = pkgs.python3.withPackages (ps: [ hatchling128 ps.installer ]);
  sdkSrc = lib.cleanSourceWith {
    src = src + "/py/openswarm";
    filter = path: type:
      let base = baseNameOf path; in
      !(base == "__pycache__" || base == ".pytest_cache" || lib.hasSuffix ".pyc" base || base == "tests");
  };
  sdkWheel = pkgs.runCommand "openswarm-sdk-wheel" { nativeBuildInputs = [ buildPython ]; } ''
    cp -r ${sdkSrc} sdk && chmod -R u+w sdk && cd sdk
    mkdir -p $out
    SOURCE_DATE_EPOCH=315532800 python3 -c '
    import sys
    from hatchling.build import build_wheel
    print(build_wheel(sys.argv[1]))' $out
    test "$(ls $out/openswarm-*.whl | wc -l)" = 1
  '';

  # ---- the guest userland: the shell tools agents use (smaller than debian:trixie-slim) -----------------------------
  toolEnv = pkgs.buildEnv {
    name = "openswarm-guest-tools";
    paths = with pkgs; [ bash coreutils findutils gnugrep gnused gawk diffutils gnutar gzip which ];
    pathsToLink = [ "/bin" ];
  };
  loader = { x86_64 = "lib64/ld-linux-x86-64.so.2"; aarch64 = "lib/ld-linux-aarch64.so.1"; }.${arch};
  # glibc carries the FHS loader; its compiled-in search path also names the libgcc output (libgcc_s.so.1 for
  # nanocodex), so the pinned glibc executables run unpatched.
  closure = pkgs.closureInfo { rootPaths = [ toolEnv pkgs.dash pkgs.glibc ]; };

  mkImage = role: name: pkgs.stdenvNoCC.mkDerivation {
    inherit name;
    dontUnpack = true;
    nativeBuildInputs = [ pkgs.fakeroot pkgs.e2fsprogs pkgs.python3 pkgs.coreutils pkgs.findutils pkgs.gnutar pkgs.gzip pkgs.file ];
    env = {
      ROLE = role;
      IMAGE_NAME = name;
      ARCH = arch;
      LOADER = loader;
      CLOSURE = "${closure}/store-paths";
      TOOL_ENV = toolEnv;
      DASH = pkgs.dash;
      GLIBC = pkgs.glibc;
      GUEST_BINS = guestBins;
      WRITE_MANIFEST = "${../guest/write-manifest.sh}";
      CA_BUNDLE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
      NANOCODEX_GZ = if arch == "x86_64" then nanocodexGz else "";
      NANOCODEX_EXE_SHA256 = nanocodexExeSha256;
      PYTHON_TGZ = if role == "world" then pythonTgz else "";
      PYTHON_EXE_SHA256 = pythonExeSha256;
      SDK_WHEEL_DIR = if role == "world" then sdkWheel else "";
      BUILD_PYTHON = buildPython;
      IMAGE_PY = "${./image.py}";
      MKE2FS_CONFIG = "${./mke2fs.conf}";
      NIXPKGS_REV = nixpkgs.rev or "dirty";
      FLAKE_LOCK_SHA256 = builtins.hashFile "sha256" ./flake.lock;
    };
    buildPhase = ''
      runHook preBuild
      fakeroot -- bash ${./build-image.sh}
      runHook postBuild
    '';
    dontInstall = true;
    dontFixup = true;
  };
in
{
  guest-bins = guestBins;
  "guest-${arch}" = mkImage "agent" "guest-${arch}";
} // lib.optionalAttrs (arch == "x86_64") {
  sdk-wheel = sdkWheel;
  # The world target is x86_64 only: the pinned interpreter is an x86_64 build (build-guest.sh).
  "world-${arch}" = mkImage "world" "world-${arch}";
}
