# Dependency advisory checks

Run the checked-in audit procedure from a checkout:

```sh
uv run python src/reports/dependency_audit.py .runs/dependency-audit
```

The output directory must be new. The script exports the locked Python runtime
and optional dependencies with hashes, then runs `pip-audit==2.10.1` against that
export and the separate LiteLLM lock. Dependency resolution and installation of
the audited packages are disabled. It also runs `npm audit` against the Smithers
development lock and the separate Prisma engine lock.

Every command has a deadline. The receipt records command outcomes, input and
output hashes, platform, package counts and skipped entries. Changed inputs,
missing results, reported vulnerabilities or skipped packages fail the check.
Keep the raw outputs with the receipt. A new dependency lock needs a new audit.

On 2026-10-13, the Mac audit reported no known vulnerabilities and no skipped
packages across 37 Python application dependencies, 120 proxy dependencies,
217 JavaScript development packages and two Prisma packages. These are advisory
database results, not a source review or a guarantee of safety. Python markers
use the audit host's platform; guest binaries, OS packages and CPU mitigations
require their own checks.

The procedure follows the [PyPA pip-audit documentation](https://github.com/pypa/pip-audit)
and [npm audit command](https://docs.npmjs.com/cli/v11/commands/npm-audit).
