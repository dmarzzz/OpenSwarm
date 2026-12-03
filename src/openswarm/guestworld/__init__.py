"""Guest-only extension worlds and their bounded, untrusted data protocol.

Importing this package never imports a bundle. A host uses bundle validation and
GuestWorld; only the fixed worker inside a confined guest loads extension code.
"""
