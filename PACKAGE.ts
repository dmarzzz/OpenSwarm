import { Smithers as S } from "@smthrs/targets";

const inputs = [
  S.file("pyproject.toml"),
  S.file("uv.lock"),
  S.file("package.json"),
  S.file("package-lock.json"),
  S.file("PACKAGE.ts"),
  S.file("README.md"),
  S.file("justfile"),
  S.glob("*.md"),
  S.file(".gitignore"),
  S.glob(".github/**/*"),
  S.file(".smithers/WORKSPACE.ts"),
  S.glob("src/**/*", { exclude: ["**/__pycache__/**", "**/*.pyc"] }),
  S.glob("tests/**/*", { exclude: ["**/__pycache__/**", "**/*.pyc"] }),
];

// Legacy Python gates run from the repository root with uv.
const python = [S.Host.bin("uv"), S.Host.bin("git")];
// Rust and SDK gates run from src/rust/ with the pinned toolchain; everything they
// write lands under .build/, .venv-rust-sdk/ or .runs/rust-migration/ (src/smithers/gate.py).
const rust = [S.Host.bin("cargo"), S.Host.bin("uv"), S.Host.bin("git"), S.Host.bin("typos")];

const gate = (name: string, tools: typeof python, timeout: string, gates: ReturnType<typeof S.Shell.Test>[] = []) =>
  S.Shell.Test({
    bin: S.Host.bin("python3"),
    args: ["src/smithers/gate.py", name],
    tools,
    data: inputs,
    gates,
    sandbox: "none",
    timeout,
  });

const lint = gate("lint", python, "10m");
const test = gate("test", python, "10m");
const cooperbenchOperator = gate("cooperbench-operator", python, "10m");
const demo = gate("demo", python, "10m");
const build = S.Shell.Build({
  bin: S.Host.bin("python3"),
  args: ["src/smithers/gate.py", "build"],
  tools: python,
  data: inputs,
  outDirs: ["dist"],
  sandbox: "none",
  timeout: "10m",
});

const rustFmt = gate("rust-fmt", rust, "10m");
const rustClippy = gate("rust-clippy", rust, "45m");
const rustTest = gate("rust-test", rust, "45m");
const rustDoctest = gate("rust-doctest", rust, "45m");
const rustDoc = gate("rust-doc", rust, "45m");
const rustDeny = gate("rust-deny", rust, "20m");
const typos = gate("typos", rust, "10m");
const sdkRuff = gate("sdk-ruff", python, "10m");
const sdkFormat = gate("sdk-format", python, "10m");
const sdkPyright = gate("sdk-pyright", python, "10m");
const sdkPytest = gate("sdk-pytest", python, "10m");
const migrationCheck = gate("migration-check", [S.Host.bin("git")], "10m");
// The documentation against itself and the code (src/docs/check.py, src/docs/build-llms.py --check).
const docs = gate("docs", [S.Host.bin("git")], "10m");
// Release binaries and the SDK wheel under .build/rust/<commit>/, digests in the receipt and build.json.
const buildRustSdk = gate("build-rust-sdk", rust, "45m");
// Unsandboxed trusted rehearsal of the built binary: 3- and 50-agent process runs against the mock gateway.
const integrationProcess = gate("integration-process", rust, "30m", [buildRustSdk]);
// Root's installed-SDK smoke (src/migration/installed_smoke.py) on the built artifacts.
const smokeInstalled = gate("smoke-installed", python, "20m", [buildRustSdk]);
// The final parity gate: the SDK suite against the pinned lab reference named by
// OPENSWARM_LAB_HARNESS, refusing an absent reference or a skip. Routine hosts lack
// the reference, so `evidence` does not gate on it; run it by name.
const sdkParityReference = gate("sdk-parity-reference", python, "20m");
// The pinned-client journey (bin/openswarm/tests/nanocodex_loop.rs, #[ignore]d everywhere else): runs
// with --run-ignored against the binary OPENSWARM_PINNED_NANOCODEX names; a missing binary fails it.
const rustPinnedClient = gate("rust-pinned-client", rust, "45m");

const evidence = S.Shell.Test({
  bin: S.Host.bin("python3"),
  args: ["src/smithers/gate.py", "verify"],
  tools: [S.Host.bin("git")],
  data: inputs,
  gates: [
    lint, test, cooperbenchOperator, demo, build,
    rustFmt, rustClippy, rustTest, rustDoctest, rustDoc, rustDeny, typos,
    sdkRuff, sdkFormat, sdkPyright, sdkPytest,
    buildRustSdk, integrationProcess, smokeInstalled, migrationCheck, docs,
  ],
  sandbox: "none",
  timeout: "30s",
});

export const Package = S.Package({
  targets: {
    lint,
    test,
    "cooperbench-operator": cooperbenchOperator,
    demo,
    build,
    "rust-fmt": rustFmt,
    "rust-clippy": rustClippy,
    "rust-test": rustTest,
    "rust-doctest": rustDoctest,
    "rust-doc": rustDoc,
    "rust-deny": rustDeny,
    typos,
    "sdk-ruff": sdkRuff,
    "sdk-format": sdkFormat,
    "sdk-pyright": sdkPyright,
    "sdk-pytest": sdkPytest,
    "build-rust-sdk": buildRustSdk,
    "integration-process": integrationProcess,
    "smoke-installed": smokeInstalled,
    "migration-check": migrationCheck,
    docs,
    "sdk-parity-reference": sdkParityReference,
    "rust-pinned-client": rustPinnedClient,
    evidence,
  },
});
