"""Shared pytest fixtures.

`tmp` is the appdata directory the settings store writes into. The unit tests
take it as a plain path string so they stay independent of the container.
"""

import tempfile

import pytest


@pytest.fixture
def tmp():
    with tempfile.TemporaryDirectory(prefix="netspy-test-") as d:
        yield d
