#!/usr/bin/env python3
"""Exercise CLI failure paths without contacting the desktop audio server."""
import json
import os
import pathlib
import subprocess
import sys
import tempfile

binary = pathlib.Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory(prefix="micstudio-preset-failures-") as tmp:
    root = pathlib.Path(tmp)
    fake = root / "bin"
    fake.mkdir()
    env = dict(os.environ, HOME=tmp, XDG_CONFIG_HOME=str(root / ".config"),
               XDG_RUNTIME_DIR=tmp, PIPEWIRE_RUNTIME_DIR=tmp,
               PIPEWIRE_REMOTE="micstudio-test-no-server",
               PULSE_SERVER="unix:" + tmp + "/no-pulse",
               PATH=str(fake) + ":" + os.environ["PATH"])

    def stub(name, script):
        path = fake / name
        path.write_text("#!/bin/sh\n" + script + "\n")
        path.chmod(0o755)

    def run(*args):
        return subprocess.run([str(binary), *args], env=env, capture_output=True,
                              text=True, timeout=10)

    def files():
        return {p.name: p.read_bytes() for p in (root / ".config/micstudio").glob("*.toml")}

    # Refuse real server commands even if the fixture is malformed.
    stub("pw-cli", "exit 99")
    stub("wpctl", "exit 99")
    stub("pw-dump", "exit 0")
    assert run("list").returncode == 0
    # Initialize defaults on first use; test preservation of existing state.
    run("noise", "status")
    assert "settings.toml" in files()
    before = files()
    result = run("voice", "Deep Voice")
    assert result.returncode != 0 and "missing" in result.stderr, result
    assert files() == before
    print("Missing virtual source: persisted state unchanged")

    # A complete synthetic readback snapshot for all controls written by a preset.
    values = {
        'dpdfnet:Attenuation Limit (dB)': 0.0,
        'pitch_shifter:Semitones': 0.0,
        'pitch_shifter:Octaves': 0.0,
        'pitch_shifter:Cents': 0.0,
        'pitch_shifter:Formant Preserving': False,
        'pitch_shifter:Wet-Dry Mix': 0.0,
        'ringmod:Modulation depth (0=none, 1=AM, 2=RM)': 0.0,
        'ringmod:Frequency (Hz)': 0.0,
        'ringmod:Sine level': 0.0,
        'ringmod:Square level': 0.0,
        'decimator:Bit depth': 0.0,
        'decimator:Sample rate (Hz)': 0.0,
        'flanger:Bypass': False,
        'flanger:Rate (Hz)': 0.0,
        'flanger:Wet amount (G)': 0.0,
        'delay:Dry/wet mix': 0.0,
        'delay:First delay (s)': 0.0,
        'delay:Feedback (%)': 0.0,
        'eq_hpf:Freq': 0.0,
        'eq_lpf:Freq': 0.0,
        'eq_peak:Freq': 0.0,
        'eq_peak:Gain': 0.0,
        'eq_peak:Q': 0.0,
        'eq_80:Gain': 0.0,
        'eq_400:Gain': 0.0,
        'eq_3k5:Gain': 0.0,
        'compressor:Attack threshold (G)': 0.0,
        'compressor:Makeup gain (G)': 0.0,
        'compressor:Ratio': 0.0,
        'compressor:Attack time (ms)': 0.0,
        'compressor:Hold time (ms)': 0.0,
        'compressor:Release time (ms)': 0.0,
        'limiter:Input gain (G)': 0.0,
        'limiter:Output gain (G)': 0.0,
    }
    state = root / "controls.json"
    state.write_text(json.dumps(values))
    env["MICSTUDIO_MOCK_STATE"] = str(state)
    # Stateful mock: accept an entire update or inject partial application.
    (fake / "pw-dump").write_text("""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
if sys.argv[1] == "ghelper-audio":
    print(json.dumps([{"id":11,"info":{"props":{"node.name":"ghelper-audio"}}}]))
else:
    values=json.loads(Path(os.environ["MICSTUDIO_MOCK_STATE"]).read_text())
    print(json.dumps([{"id":12,"info":{"props":{"node.name":"capture.ghelper-audio"},
        "params":{"Props":[{"params":[item for pair in values.items() for item in pair]}]}}}]))
""")
    (fake / "pw-cli").write_text(r"""#!/usr/bin/env python3
import json, os, re, sys
from pathlib import Path
path=Path(os.environ["MICSTUDIO_MOCK_STATE"])
mode=os.environ.get("MICSTUDIO_MOCK_MODE","accept")
if mode == "reject":
    print("rejected",file=sys.stderr);sys.exit(1)
if mode == "ignore":
    sys.exit(0)
values=json.loads(path.read_text())
pairs=re.findall(r'"([^"]+)"\s+([^,\]\s]+)',sys.argv[-1])
for key, val in pairs:
    values[key]=json.loads(val)
    if mode == "partial" and not (path.parent/"rejected-once").exists():
        break
if mode == "partial" and not (path.parent/"rejected-once").exists():
    (path.parent/"rejected-once").touch()
    path.write_text(json.dumps(values))
    print("partial rejection",file=sys.stderr);sys.exit(1)
path.write_text(json.dumps(values))
""")
    for name in ("pw-dump", "pw-cli"):
        (fake / name).chmod(0o755)
    stub("wpctl", "exit 1")
    def unchanged(args, mode, message):
        state.write_text(json.dumps(values))
        env["MICSTUDIO_MOCK_MODE"] = mode
        result = run(*args)
        assert result.returncode != 0 and message in result.stderr, result
        assert files() == before, args
        assert json.loads(state.read_text()) == values, (args, mode)
    for args in [("voice", "Deep Voice"), ("reset", "clean"), ("reset", "all")]:
        unchanged(args, "reject", "DSP update failed")
    print("Rejected preset/reset: disk and live controls unchanged")
    unchanged(("voice", "Deep Voice"), "ignore", "DSP update not verified")
    print("Silently ignored update: disk and live controls unchanged")
    unchanged(("voice", "Deep Voice"), "partial", "previous controls restored")
    print("Partial update rejection: exact live controls restored")
    for args in [("voice", "Deep Voice"), ("reset", "clean"), ("reset", "all")]:
        unchanged(args, "accept", "Cannot select MicStudio")
    print("Default-source rejection: exact live controls and saved state restored")
