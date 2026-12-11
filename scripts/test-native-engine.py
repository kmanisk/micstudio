#!/usr/bin/env python3
"""Build and test the experimental engine in a private synthetic PipeWire graph."""
import json
import math
import os
from pathlib import Path
import signal
import shutil
import struct
import subprocess as sp
import tempfile
import time
import wave

repo = Path(__file__).resolve().parent.parent
build = sp.run(["cargo", "test", "--locked", "--offline", "-j", "2", "--test",
                "native_engine", "--no-run", "--message-format=json"],
               cwd=repo, check=True, capture_output=True, text=True)
binary = next(x["executable"] for x in map(json.loads, build.stdout.splitlines())
              if x.get("executable") and x.get("target", {}).get("name") == "native_engine")
with tempfile.TemporaryDirectory(prefix="micstudio-native-test-") as tmp:
    d = Path(tmp)
    for name in ("runtime", "conf", "home", "conf/pipewire.conf.d"):
        (d / name).mkdir()
    (d / "runtime").chmod(0o700)
    shutil.copy("/usr/share/pipewire/pipewire.conf", d / "conf/pipewire.conf")
    (d / "conf/pipewire.conf.d/01-test.conf").write_text(
        "context.properties = { core.name = micstudio-native-test module.rt = false "
        "default.clock.rate = 48000 default.clock.allowed-rates = [ 48000 ] "
        "default.clock.quantum = 480 default.clock.min-quantum = 480 default.clock.max-quantum = 480 }")
    env = dict(os.environ, HOME=str(d / "home"), XDG_CONFIG_HOME=str(d / "home/.config"),
               XDG_STATE_HOME=str(d / "home/.local/state"), XDG_RUNTIME_DIR=str(d / "runtime"),
               PIPEWIRE_RUNTIME_DIR=str(d / "runtime"), PIPEWIRE_REMOTE="micstudio-native-test",
               DBUS_SESSION_BUS_ADDRESS="unix:path=" + str(d / "runtime/no-session-bus"),
               PULSE_SERVER="unix:" + str(d / "runtime/no-pulse"),
               MICSTUDIO_TEST_RECORDING=str(d / "recorded.wav"))
    children = []
    def start(args, name, extra=None):
        with (d / (name + ".log")).open("w") as log:
            child = sp.Popen(args, env=dict(env, **(extra or {})), stdout=log, stderr=sp.STDOUT)
        children.append(child)
        return child
    def wait_node(name):
        for _ in range(60):
            result = sp.run(["pw-dump", name], env=env, capture_output=True, text=True, timeout=3)
            try:
                if any(x.get("info", {}).get("props", {}).get("node.name") == name
                       for x in json.loads(result.stdout)):
                    return
            except ValueError:
                pass
            time.sleep(.1)
        raise RuntimeError("missing node: " + name)
    try:
        start(["pipewire"], "server", {"PIPEWIRE_CONFIG_DIR": str(d / "conf")})
        for _ in range(50):
            if (d / "runtime/micstudio-native-test").exists():
                break
            time.sleep(.1)
        else:
            raise RuntimeError("private server did not start")
        start(["wireplumber", "-p", "policy"], "policy")
        start(["pw-loopback", "-c", "1", "-m", "[ MONO ]",
               "-i", "{ media.class = Audio/Sink node.name = fixture_sink audio.position = [ MONO ] }",
               "-o", "{ media.class = Audio/Source node.name = alsa_input.pci-0000_00_1f.3.analog-stereo audio.position = [ MONO ] }"], "fixture")
        wait_node("fixture_sink")
        wait_node("alsa_input.pci-0000_00_1f.3.analog-stereo")
        with wave.open(str(d / "signal.wav"), "wb") as w:
            w.setparams((1, 2, 48000, 0, "NONE", "not compressed"))
            # Amplitude-modulated harmonic signal with speech-band energy.
            w.writeframes(b"".join(struct.pack("<h", int((.5+.5*math.sin(i*2*math.pi*3/48000))*
                            (3500*math.sin(i*2*math.pi*220/48000)+1800*math.sin(i*2*math.pi*660/48000))))
                            for i in range(48000*12)))
        start(["pw-play", "--target", "fixture_sink", str(d / "signal.wav")], "play")
        test = sp.run([binary, "--ignored", "--nocapture", "--test-threads=1"], env=env,
                      capture_output=True, text=True, timeout=20)
        print(test.stdout, test.stderr, flush=True)
        test.check_returncode()
        with wave.open(str(d / "recorded.wav"), "rb") as w:
            samples = struct.unpack("<" + "h"*w.getnframes(), w.readframes(w.getnframes()))
        assert samples and max(map(abs, samples)) > 3, "native source output is silent"
        print("Native public source: recorded", len(samples), "synthetic samples; peak", max(map(abs, samples)))
    except BaseException:
        for path in d.glob("*.log"):
            print(path.name, path.read_text()[-2000:])
        raise
    finally:
        for child in reversed(children):
            if child.poll() is None:
                child.send_signal(signal.SIGINT)
                try:
                    child.wait(3)
                except sp.TimeoutExpired:
                    child.kill()
                    child.wait()
