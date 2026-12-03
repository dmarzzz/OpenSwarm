"""Attestation parsing guards; Linux proof requires actual service UIDs."""
import pytest

from openswarm.service_smoke import prove, verify_process_status


def status():
    return {"Uid": "65011\t65011\t65011\t65011", "Gid": "65011\t65011\t65011\t65011",
            "Groups": "", "NoNewPrivs": "1", "CapInh": "0000000000000000",
            "CapPrm": "0000000000000000", "CapEff": "0000000000000000",
            "CapAmb": "0000000000000000", "CapBnd": "000001ffffffffff", "Seccomp": "0"}


def test_service_status_records_bounding_set_without_claiming_seccomp():
    document = status()
    assert verify_process_status(document, 65011) == document
    assert document["Seccomp"] == "0"  # UID separation does not claim a seccomp sandbox.


@pytest.mark.parametrize("field,value", [("Uid", "65011 65011 0 65011"),
                                         ("Gid", "65011 65011 65011 0"),
                                         ("Groups", "65011"), ("NoNewPrivs", "0"),
                                         ("CapInh", "1"), ("CapPrm", "1"),
                                         ("CapEff", "1"), ("CapAmb", "1")])
def test_service_status_rejects_retained_authority(field, value):
    document = status()
    document[field] = value
    with pytest.raises(RuntimeError):
        verify_process_status(document, 65011)


async def test_service_proof_requires_actual_linux_root(monkeypatch, tmp_path):
    monkeypatch.setattr("openswarm.service_smoke.platform.system", lambda: "Darwin")
    with pytest.raises(RuntimeError, match="Linux root"):
        await prove(tmp_path)
    monkeypatch.setattr("openswarm.service_smoke.platform.system", lambda: "Linux")
    monkeypatch.setattr("openswarm.service_smoke.os.geteuid", lambda: 501)
    with pytest.raises(RuntimeError, match="Linux root"):
        await prove(tmp_path)
    assert not list(tmp_path.iterdir())
