"""Dependency inputs must fail closed before invoking an image builder."""

import pytest

from build_image import build, validate_rust_lockfile


@pytest.mark.parametrize(
    "pins,reason",
    [
        ("--no-deps==1\n", "exact package"),
        ("https://example.com/package.whl\n", "exact package"),
        ("pytest>=9\n", "exact package"),
        ("pytest==9.*\n", "exact package"),
        ('pytest==9.1.0; python_version > "3"\n', "exact package"),
        ("\n", "exact package"),
        ("pytest_mock==3.15.1\nPytest-Mock==3.15.0\n", "duplicate dependency"),
    ],
)
def test_refuse_unpinned_or_ambiguous_dependencies(tmp_path, monkeypatch, pins, reason):
    requirements = tmp_path / "requirements.txt"
    requirements.write_text(pins)
    output = tmp_path / "image"

    def unexpected_builder(*args, **kwargs):
        pytest.fail("invalid dependency input reached the builder")

    monkeypatch.setattr("build_image.subprocess.run", unexpected_builder)
    with pytest.raises(ValueError, match=reason):
        build(
            "base@sha256:" + "a" * 64,
            tmp_path / "unread-assignments.json",
            output,
            "fixture:test",
            profile="python311",
            python_image="python@sha256:" + "b" * 64,
            python_requirements=requirements,
        )
    assert not output.exists()


@pytest.mark.parametrize("version", [None, "8", "latest", "8.15.9;echo bad", "8.15.9\n", "9.5.0"])
def test_node_requires_exact_supported_package_manager(tmp_path, version):
    repo = tmp_path / "repo"
    repo.mkdir()
    (repo / "pnpm-lock.yaml").write_text("lockfileVersion: '6.0'\n")
    with pytest.raises(ValueError, match="exact pnpm"):
        build(
            "base@sha256:" + "a" * 64, tmp_path / "absent", tmp_path / "out",
            "fixture:test", repo=repo, profile="node22",
            node_image="node@sha256:" + "b" * 64, pnpm_version=version,
        )
    assert not (tmp_path / "out").exists()


@pytest.mark.parametrize("profile,kwargs", [
    ("go121", {}),
    ("go122", {"go_image": "golang:latest"}),
    ("minimal", {"go_image": "go@sha256:" + "b" * 64}),
    ("minimal", {"node_image": "node@sha256:" + "b" * 64}),
    ("node22", {"node_image": "node:22", "pnpm_version": "8.15.9"}),
    ("pillow-python311", {"python_image": "python@sha256:" + "b" * 64}),
    ("tiktoken-python311", {"python_image": "python@sha256:" + "b" * 64}),
    ("minimal", {"rust_image": "rust@sha256:" + "b" * 64}),
    ("llama-python310", {"python_image": "python@sha256:" + "b" * 64}),
    ("python312", {"python_image": "python@sha256:" + "b" * 64}),
    ("python312", {"python_image": "python:3.12"}),
])
def test_incompatible_or_unpinned_runtime_fails_before_io(tmp_path, profile, kwargs):
    with pytest.raises(ValueError):
        build(
            "base@sha256:" + "a" * 64, tmp_path / "absent", tmp_path / "out",
            "fixture:test", profile=profile, **kwargs,
        )
    assert not (tmp_path / "out").exists()


@pytest.mark.parametrize("dependency,reason", [
    ('source = "git+https://example.com/dependency"', "crates.io checksums"),
    ('source = "registry+https://github.com/rust-lang/crates.io-index"', "crates.io checksums"),
    ('', "local root"),
    ('source = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "bad"', "crates.io checksums"),
])
def test_rust_lock_rejects_unpinned_or_extra_local_packages(tmp_path, dependency, reason):
    (tmp_path / "Cargo.toml").write_text('[package]\nname="tiktoken"\nversion="0.9.0"\n')
    lock = tmp_path / "Cargo.lock"
    lock.write_text('version=3\n[[package]]\nname="tiktoken"\nversion="0.9.0"\n'
                    '[[package]]\nname="dependency"\nversion="1.0.0"\n' + dependency)
    with pytest.raises(ValueError, match=reason):
        validate_rust_lockfile(lock, tmp_path)


def test_rust_lock_accepts_reference_graph_and_checks_root(tmp_path):
    manifest = tmp_path / "Cargo.toml"
    manifest.write_text('[package]\nname="tiktoken"\nversion="0.9.0"\n')
    lock = tmp_path / "Cargo.lock"
    lock.write_text('version=3\n[[package]]\nname="tiktoken"\nversion="0.9.0"\n'
                    '[[package]]\nname="dependency"\nversion="1.0.0"\n'
                    'source="registry+https://github.com/rust-lang/crates.io-index"\n'
                    'checksum="' + 'a' * 64 + '"\n')
    validate_rust_lockfile(lock, tmp_path)
    manifest.write_text('[package]\nname="tiktoken"\nversion="0.10.0"\n')
    with pytest.raises(ValueError, match="local root"):
        validate_rust_lockfile(lock, tmp_path)
