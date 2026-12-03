"""Minimal guest-only bundle using the image's pinned market implementation."""
from openswarm.worlds.market import Market


class GuestMarket(Market):
    name = "guest-market"
