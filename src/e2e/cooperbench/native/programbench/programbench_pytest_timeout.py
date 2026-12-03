# From facebookresearch/ProgramBench src/programbench/eval/pytest_timeout_retry.py at 895f6591 (MIT, Copyright (c) Meta Platforms, Inc. and affiliates), unchanged.
from __future__ import annotations

import os
import signal
import threading

import pytest
import pytest_timeout

_ORIGINAL_PYTHONPATH_ENV = "PROGRAMBENCH_PYTEST_ORIGINAL_PYTHONPATH"
_ORIGINAL_PYTEST_ADDOPTS_ENV = "PROGRAMBENCH_PYTEST_ORIGINAL_ADDOPTS"
_SETTINGS_ATTR = "_programbench_timeout_settings"


def _restore_environment_variable(snapshot_name, target_name):
    if snapshot_name not in os.environ:
        return
    original_value = os.environ.pop(snapshot_name)
    if original_value:
        os.environ[target_name] = original_value
    else:
        os.environ.pop(target_name, None)


def _restore_pytest_environment():
    _restore_environment_variable(_ORIGINAL_PYTHONPATH_ENV, "PYTHONPATH")
    _restore_environment_variable(_ORIGINAL_PYTEST_ADDOPTS_ENV, "PYTEST_ADDOPTS")


@pytest.hookimpl(hookwrapper=True, tryfirst=True)
def pytest_runtest_protocol(item):
    _restore_pytest_environment()
    yield


def _cancel_timer(item):
    cancel = getattr(item, "cancel_timeout", None)
    if cancel is not None:
        cancel()


@pytest.hookimpl(hookwrapper=True, tryfirst=True)
def pytest_runtest_setup(item):
    settings = getattr(item, _SETTINGS_ATTR, None)
    if settings is not None and settings.func_only is False:
        _cancel_timer(item)
        _install_signal_timer(item, settings)
    yield


@pytest.hookimpl(hookwrapper=True, tryfirst=True)
def pytest_runtest_teardown(item):
    try:
        yield
    finally:
        settings = getattr(item, _SETTINGS_ATTR, None)
        if settings is not None and settings.func_only is False:
            _cancel_timer(item)


def _raise_timeout(item, settings):
    if hasattr(settings, "disable_debugger_detection"):
        pytest_timeout.timeout_sigalrm(item, settings)
    else:
        pytest_timeout.timeout_sigalrm(item, settings.timeout)


def _install_signal_timer(item, settings):
    def handler(signum, frame):
        __tracebackhide__ = True
        disable_debugger_detection = getattr(
            settings, "disable_debugger_detection", False
        )
        if not disable_debugger_detection and pytest_timeout.is_debugging():
            return
        _raise_timeout(item, settings)

    def cancel():
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, signal.SIG_DFL)

    item.cancel_timeout = cancel
    signal.signal(signal.SIGALRM, handler)
    signal.setitimer(signal.ITIMER_REAL, settings.timeout)


@pytest.hookimpl(tryfirst=True, optionalhook=True)
def pytest_timeout_set_timer(item, settings):
    if settings.method != "signal":
        return None
    if threading.current_thread() is not threading.main_thread():
        return None

    setattr(item, _SETTINGS_ATTR, settings)
    _install_signal_timer(item, settings)
    return True
