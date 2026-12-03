import { Smithers as S } from "@smthrs/targets";

const runtime = S.Runtime.Node({ version: ">=26.4.0" });

export const Workspace = S.Workspace("openswarm", {
  repository: "git+https://github.com/dmarzzz/OpenSwarm.git",
  cache: S.Cache({
    directory: ".flows",
    hostDirectories: [".venv", ".venv-rust-sdk", ".uv-cache", ".build", ".pytest_cache", ".ruff_cache"],
  }),
  runtime,
  packageManager: S.PackageManager.Pnpm({ version: "11.25.0", runtime }),
  nodeModules: S.Npm.NodeModules({ packageJson: S.file("//package.json") }),
  host: S.Host({ bins: ["git", "uv", "python3", "cargo", "typos"] }),
  // These targets execute reviewed developer tooling on the build host.
  // OpenSwarm's agent sandbox is an independent, fail-closed runtime boundary.
  sandboxes: S.Sandboxes({ default: S.Sandbox.None() }),
  // Builds (.build), the SDK environment (.venv-rust-sdk) and run evidence (.runs) never join the graph.
  discovery: {
    prune: [
      ".research", ".runs", ".build", ".venv", ".venv-rust-sdk", ".uv-cache",
      ".pytest_cache", ".ruff_cache", "output", "artifacts",
    ],
  },
});
