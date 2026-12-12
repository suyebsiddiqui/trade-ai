"""Rust port parity (docs/RUST_PORT.md): the Rust code must give exactly what the Python code gives.
Skipped when the Rust tool isn't built (cd rust; cargo build --release)."""
import json
import math
import subprocess

import pytest

from src.config import ROOT, load_settings
from src.data import load_panel

TC = ROOT / "rust" / "target" / "release" / "tc.exe"
pytestmark = pytest.mark.skipif(not TC.exists(), reason="Rust tool not built (cd rust; cargo build --release)")


def tc(*args) -> dict:
    out = subprocess.run([str(TC), *args], capture_output=True, text=True, timeout=120, check=True).stdout
    return json.loads(out)


def test_phase1_settings_identical_to_python():
    py = json.loads(json.dumps(load_settings(), sort_keys=True))
    rs = tc("settings", str(ROOT))
    assert rs == py


@pytest.mark.parametrize("folder,how,keys", [
    ("raw", "outer", ["CNDX", "IGLN", "CSPX", "SEMI"]),        # SEMI starts later: outer join leaves gaps
    ("raw", "inner", ["CNDX", "IGLN", "SEMI"]),
    ("long", "outer", ["IGLN", "ISLN", "IPLT", "IPDM"]),
])
def test_phase1_panels_identical_to_python(folder, how, keys):
    py = load_panel(keys, how=how, folder=folder)
    rs = tc("panel", str(ROOT), folder, how, ",".join(keys))
    assert rs["dates"] == [d.strftime("%Y-%m-%d") for d in py["close"].index]
    for field in ("close", "open"):
        for j, k in enumerate(keys):
            col = py[field][k].tolist()
            got = rs[field][j]
            assert len(got) == len(col)
            for a, b in zip(got, col):
                assert (a is None and math.isnan(b)) or (a is not None and a == b), (field, k)
