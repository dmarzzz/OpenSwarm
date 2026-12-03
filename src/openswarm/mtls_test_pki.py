"""Offline, short-lived certificates for transport tests; not a production CA.

Requires cryptography, already in the locked development environment. The CA
private key stays in memory; leaf private keys are exclusive mode-0600 files.
Never copy these keys into run reports or artifacts.
"""
from __future__ import annotations

from datetime import datetime, timedelta, timezone
import os
from pathlib import Path

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import ExtendedKeyUsageOID, NameOID

from .mtls import TLSFiles, _name, identity_uri


class EphemeralAuthority:
    def __init__(self, root: Path):
        root.mkdir(mode=0o700, exist_ok=False)
        self.root = root
        self.key = ec.generate_private_key(ec.SECP256R1())
        self.now = datetime.now(timezone.utc)
        name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "OpenSwarm isolated transport proof CA")])
        self.ca = (x509.CertificateBuilder().subject_name(name).issuer_name(name).public_key(self.key.public_key())
            .serial_number(x509.random_serial_number()).not_valid_before(self.now - timedelta(minutes=1))
            .not_valid_after(self.now + timedelta(hours=2))
            .add_extension(x509.BasicConstraints(ca=True, path_length=0), critical=True)
            .add_extension(x509.KeyUsage(False, False, False, False, False, True, True, None, None), critical=True)
            .add_extension(x509.SubjectKeyIdentifier.from_public_key(self.key.public_key()), critical=False)
            .sign(self.key, hashes.SHA256()))
        self._write(root / "ca.pem", self.ca.public_bytes(serialization.Encoding.PEM))

    @staticmethod
    def _write(path, raw):
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "wb") as stream:
            stream.write(raw)

    def issue(self, game, box=None, *, expired=False, name=None):
        _name(game)
        if box is not None:
            _name(box)
        leaf = name or (game + "-" + (box or "server"))
        _name(leaf)
        key = ec.generate_private_key(ec.SECP256R1())
        names = [x509.UniformResourceIdentifier(identity_uri(game, box))]
        if box is None:
            names.append(x509.DNSName("openswarm-" + game + ".internal"))
        subject = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, leaf)])
        cert = (x509.CertificateBuilder().subject_name(subject).issuer_name(self.ca.subject)
            .public_key(key.public_key()).serial_number(x509.random_serial_number())
            .not_valid_before(self.now - timedelta(minutes=10))
            .not_valid_after(self.now - timedelta(minutes=1) if expired else self.now + timedelta(hours=1))
            .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
            .add_extension(x509.KeyUsage(True, False, False, False, False, False, False, None, None), critical=True)
            .add_extension(x509.ExtendedKeyUsage([ExtendedKeyUsageOID.SERVER_AUTH if box is None
                                                  else ExtendedKeyUsageOID.CLIENT_AUTH]), critical=False)
            .add_extension(x509.SubjectAlternativeName(names), critical=False)
            .add_extension(x509.SubjectKeyIdentifier.from_public_key(key.public_key()), critical=False)
            .add_extension(x509.AuthorityKeyIdentifier.from_issuer_public_key(self.key.public_key()), critical=False)
            .sign(self.key, hashes.SHA256()))
        certificate, private = self.root / (leaf + ".pem"), self.root / (leaf + ".key")
        self._write(certificate, cert.public_bytes(serialization.Encoding.PEM))
        self._write(private, key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8,
                                              serialization.NoEncryption()))
        return TLSFiles(self.root / "ca.pem", certificate, private), cert.fingerprint(hashes.SHA256()).hex()
