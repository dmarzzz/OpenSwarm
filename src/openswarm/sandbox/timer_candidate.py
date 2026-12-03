"""Compatibility name for the reviewed runtime timer provider.

The diagnostic and installed lifecycle share one implementation. Selecting this
class does not attest physical-host mitigations or all host interrupt costs.
"""
from .timer_accounting import TimerAccountingProvider

TimerAccountingCandidate = TimerAccountingProvider
