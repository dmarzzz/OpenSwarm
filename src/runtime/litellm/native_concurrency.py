"""Retired native LiteLLM concurrency acceptance launcher.

The prior deployment and acceptance source remains in Git history. The raw
usage broker is tested with an isolated PostgreSQL and synthetic proxy fixture;
this launcher must not send new calls to the priced upstream runtime.
"""


def main():
    """Refuse before reading credentials, creating keys or starting clients."""
    raise SystemExit(
        'legacy LiteLLM runtime retired: upstream calculates token costs; use Rust gateway'
    )


if __name__ == '__main__':
    main()
