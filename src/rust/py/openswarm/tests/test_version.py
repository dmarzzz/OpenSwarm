import openswarm


def test_version():
    assert openswarm.__version__.startswith("0.1")
