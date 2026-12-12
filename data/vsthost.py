#!/usr/bin/env python3
"""Crossfade VST host helper.

Hosts one channel's VST plugins headlessly through Carla's engine library
(no Carla UI), controlled by Crossfade over a JSON-lines protocol. The same
protocol is spoken by the Windows host (crossfade-vsthost.exe); changes to
it must stay additive.

  stdin  <- {"cmd": "load", "plugins": [{"cfg_id", "path", "format",
             "name", "label", "unique_id", "active",
             "params": {"<index>": value}}, ...]}
  stdin  <- {"cmd": "set", "cfg_id": N, "param": I, "value": V}
  stdin  <- {"cmd": "active", "cfg_id": N, "on": true}
  stdin  <- {"cmd": "show_ui", "cfg_id": N, "on": true}
  stdin  <- {"cmd": "quit"}

Live rack edits (advertised by "edit" in the ready reply's caps):

  stdin  <- {"cmd": "add", "plugin": {<one "load" entry>}}
            Appends the plugin to the end of the rack; answered with a
            "loaded" reply listing just that plugin.
  stdin  <- {"cmd": "remove", "cfg_id": N}
            Saves the plugin's state, then unloads it; answered with
            {"reply": "removed", "cfg_id": N}.
  stdin  <- {"cmd": "reorder", "cfg_ids": [N, ...]}
            Processing order of the loaded plugins, first to last. Ids that
            are not loaded are ignored; loaded ids missing from the list
            keep their relative order after the listed ones. Answered with
            {"reply": "order", "cfg_ids": [...]} (the resulting order).

Replies go to the original stdout (dup'ed before Carla can write its own
logs there):

  {"reply": "ready", "caps": ["edit", "latency"]}   (caps may be missing
    in older hosts: no live edits, no latency reports)
  {"reply": "loaded", "plugins": [{"cfg_id", "ok", "name", "has_ui",
    "error", "params": [{"index", "name", "min", "max", "def", "value",
    "toggled", "integer"}]}]}
    A failed entry ("ok": false) carries "error", a sentence for the UI,
    and optionally "error_kind": "class_mismatch" when a multi-plugin VST3
    bundle loaded a different class than the requested unique_id (Carla
    2.5 can only instantiate the first class of a bundle).
  {"reply": "param", "cfg_id": N, "param": I, "value": V}   (edited in the
    plugin's native UI; Crossfade persists it)
  {"reply": "ui", "cfg_id": N, "visible": false}            (window closed)
  {"reply": "latency", "sample_rate": SR, "plugins": [{"cfg_id": N,
    "frames": F}, ...]}   (every loaded plugin, in processing order; sent
    after load/add/remove and whenever a plugin's latency changes)
  {"reply": "removed", "cfg_id": N}
  {"reply": "order", "cfg_ids": [N, ...]}
  {"reply": "error", "error": "..."}

The engine registers as a JACK client (PipeWire) named after argv[1], in
continuous-rack mode: fixed stereo in/out ports that Crossfade wires with
pw-link. argv[2] is a directory for per-plugin state files (full plugin
state, including non-parameter data, restored on the next load).

Formats: "vst2", "vst3" and "lv2" (LV2 plugins are loaded by URI, passed
as "label"; "path" is ignored).
"""

import ctypes
import json
import os
import select
import signal
import sys
import time

CLIENT_NAME = sys.argv[1] if len(sys.argv) > 1 else "Crossfade_VST"
STATE_DIR = sys.argv[2] if len(sys.argv) > 2 else ""

# Seconds the shutdown (state saves, engine close) may take before the
# process kills itself: a plugin that hangs in its destructor must not
# leave an orphaned host behind once Crossfade is gone.
SHUTDOWN_WATCHDOG = 8

# Protocol writes must not interleave with Carla's own stdout logging:
# keep a private dup of stdout and point fd 1 at stderr before the engine
# library gets a chance to print anything.
PROTO = os.fdopen(os.dup(1), "w", buffering=1)
os.dup2(2, 1)

# Die gracefully (state saved in the finally block) when Crossfade
# terminates us on a rack rebuild or quit.
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))


def send(obj):
    PROTO.write(json.dumps(obj) + "\n")
    PROTO.flush()


def find_first(paths):
    for p in paths:
        if os.path.exists(p):
            return p
    return None


CARLA_SHARE = find_first([
    "/usr/share/carla",
    "/usr/local/share/carla",
])
CARLA_LIB = find_first([
    "/usr/lib64/carla/libcarla_standalone2.so",
    "/usr/lib/carla/libcarla_standalone2.so",
    "/usr/lib/x86_64-linux-gnu/carla/libcarla_standalone2.so",
    "/usr/local/lib/carla/libcarla_standalone2.so",
])
if not CARLA_SHARE or not CARLA_LIB:
    send({"reply": "fatal", "error": "Carla is not installed"})
    sys.exit(1)

sys.path.insert(0, CARLA_SHARE)
from carla_backend import (  # noqa: E402
    CarlaHostDLL,
    BINARY_NATIVE,
    ENGINE_CALLBACK_PARAMETER_VALUE_CHANGED,
    ENGINE_CALLBACK_UI_STATE_CHANGED,
    ENGINE_OPTION_OSC_ENABLED,
    ENGINE_OPTION_PATH_BINARIES,
    ENGINE_OPTION_PATH_RESOURCES,
    ENGINE_OPTION_PLUGIN_PATH,
    ENGINE_OPTION_PROCESS_MODE,
    ENGINE_PROCESS_MODE_CONTINUOUS_RACK,
    PARAMETER_INPUT,
    PARAMETER_IS_BOOLEAN,
    PARAMETER_IS_ENABLED,
    PARAMETER_IS_INTEGER,
    PLUGIN_HAS_CUSTOM_UI,
    PLUGIN_LV2,
    PLUGIN_VST2,
    PLUGIN_VST3,
)

PLUGIN_TYPES = {"vst2": PLUGIN_VST2, "vst3": PLUGIN_VST3, "lv2": PLUGIN_LV2}


def lv2_path():
    env = os.environ.get("LV2_PATH")
    if env:
        return env
    home = os.path.expanduser("~")
    dirs = [os.path.join(home, ".lv2"), "/usr/local/lib64/lv2", "/usr/local/lib/lv2",
            "/usr/lib64/lv2", "/usr/lib/lv2"]
    return ":".join(d for d in dirs if os.path.isdir(d))


host = CarlaHostDLL(CARLA_LIB, False)
host.set_engine_option(ENGINE_OPTION_PROCESS_MODE, ENGINE_PROCESS_MODE_CONTINUOUS_RACK, "")
host.set_engine_option(ENGINE_OPTION_PATH_BINARIES, 0, os.path.dirname(CARLA_LIB))
resources = os.path.join(os.path.dirname(CARLA_LIB), "resources")
if os.path.isdir(resources):
    host.set_engine_option(ENGINE_OPTION_PATH_RESOURCES, 0, resources)
# LV2 plugins are looked up by URI in this path (and their editors are
# bridged by Carla's carla-bridge-lv2-* tools from the binaries path).
host.set_engine_option(ENGINE_OPTION_PLUGIN_PATH, PLUGIN_LV2, lv2_path())
# One engine runs per channel; without this they all race for the same
# OSC control ports and the losers fail.
host.set_engine_option(ENGINE_OPTION_OSC_ENABLED, 0, "")

# carla_get_plugin_latency is not wrapped by carla_backend.py (2.5); bind it
# directly when the library exports it.
try:
    _get_latency = host.lib.carla_get_plugin_latency
    _get_latency.argtypes = (ctypes.c_void_p, ctypes.c_uint)
    _get_latency.restype = ctypes.c_uint32
except AttributeError:
    _get_latency = None

# Loaded plugins in processing order; a cfg_id's position is its Carla
# plugin id. Carla compacts ids on removal and swaps them on
# switch_plugins, exactly like this list does.
rack = []


def pid_of(cfg_id):
    try:
        return rack.index(cfg_id)
    except ValueError:
        return None


def state_file(cfg_id):
    return os.path.join(STATE_DIR, f"p{cfg_id}.carxs") if STATE_DIR else None


def save_state(cfg_id):
    """Save a plugin's full state atomically: write a temporary sibling and
    swap it in only once Carla reports success, so a save cut short (crash,
    kill) never truncates the last good state file."""
    pid = pid_of(cfg_id)
    path = state_file(cfg_id)
    if pid is None or not path:
        return
    pending = f"{path}.{os.getpid()}.tmp.carxs"
    try:
        if host.save_plugin_state(pid, pending) and os.path.getsize(pending) > 0:
            os.replace(pending, path)
    except Exception:
        pass
    finally:
        try:
            os.unlink(pending)
        except OSError:
            pass


def engine_callback(handle, action, plugin_id, value1, value2, value3, valuef, value_str):
    if not 0 <= plugin_id < len(rack):
        return
    cfg_id = rack[plugin_id]
    if action == ENGINE_CALLBACK_PARAMETER_VALUE_CHANGED and value1 >= 0:
        send({"reply": "param", "cfg_id": cfg_id, "param": value1, "value": valuef})
    elif action == ENGINE_CALLBACK_UI_STATE_CHANGED and value1 == 0:
        # Editor window closed: capture whatever was edited in it.
        save_state(cfg_id)
        send({"reply": "ui", "cfg_id": cfg_id, "visible": False})


def file_callback(ptr, action, is_dir, title, filter_str):
    return ""


host.set_engine_callback(engine_callback)
host.set_file_callback(file_callback)

if not host.engine_init("JACK", CLIENT_NAME):
    send({"reply": "fatal", "error": host.get_last_error() or "engine init failed"})
    sys.exit(1)

send({"reply": "ready", "caps": ["edit", "latency"]})


def param_dump(pid):
    out = []
    for i in range(host.get_parameter_count(pid)):
        data = host.get_parameter_data(pid, i)
        if data["type"] != PARAMETER_INPUT or not (data["hints"] & PARAMETER_IS_ENABLED):
            continue
        info = host.get_parameter_info(pid, i)
        rng = host.get_parameter_ranges(pid, i)
        out.append({
            "index": i,
            "name": info["name"] or f"Parameter {i}",
            "min": rng["min"],
            "max": rng["max"],
            "def": rng["def"],
            "value": host.get_current_parameter_value(pid, i),
            "toggled": bool(data["hints"] & PARAMETER_IS_BOOLEAN),
            "integer": bool(data["hints"] & PARAMETER_IS_INTEGER),
        })
    return out


def load_one(p):
    """Append one plugin to the rack; returns its "loaded" entry."""
    cfg_id = p["cfg_id"]
    fmt = p.get("format") or "vst2"
    ptype = PLUGIN_TYPES.get(fmt)
    if ptype is None:
        return {"cfg_id": cfg_id, "ok": False, "error": f"Unsupported plugin format “{fmt}”"}
    if cfg_id in rack:
        return {"cfg_id": cfg_id, "ok": False, "error": "This plugin is already loaded"}
    # Carla selects a sub-plugin of a multi-plugin binary by the name
    # (VST2 shells) or uniqueId argument; LV2 plugins by URI (label).
    name = p.get("name") or None
    label = p.get("label") or None
    unique_id = int(p.get("unique_id") or 0)
    path = p.get("path") or ""
    if ptype == PLUGIN_LV2:
        path = ""
    before = host.get_current_plugin_count()
    try:
        ok = host.add_plugin(BINARY_NATIVE, ptype, path, name, label, unique_id, None, 0)
    except Exception:  # defensive: a bad binary must not kill us
        ok = False
    if not ok or host.get_current_plugin_count() != before + 1:
        return {
            "cfg_id": cfg_id,
            "ok": False,
            "error": host.get_last_error() or "Could not load the plugin",
        }
    pid = before
    info = host.get_plugin_info(pid)
    actual_id = int(info.get("uniqueId") or 0)
    if ptype == PLUGIN_VST3 and unique_id and actual_id and actual_id != unique_id:
        # Carla 2.5 instantiates the first class of a multi-plugin VST3
        # bundle whatever was asked for. Running that one instead would
        # process audio through the wrong effect and feed it another
        # plugin's saved state, so refuse before touching either.
        host.remove_plugin(pid)
        actual = info.get("label") or info.get("name") or "another plugin"
        requested = name or label or "the requested plugin"
        return {
            "cfg_id": cfg_id,
            "ok": False,
            "error_kind": "class_mismatch",
            "error": (
                f"Carla loaded “{actual}” instead of “{requested}”: this Carla "
                "version can only load the first plugin of a multi-plugin "
                "VST3 bundle"
            ),
        }
    rack.append(cfg_id)
    # Full state (including non-parameter data edited in the plugin's
    # own window) first, then explicit parameter values on top.
    spath = state_file(cfg_id)
    if spath and os.path.exists(spath):
        try:
            host.load_plugin_state(pid, spath)
        except Exception:
            pass
    for key, value in (p.get("params") or {}).items():
        try:
            host.set_parameter_value(pid, int(key), float(value))
        except Exception:
            pass
    # Backend-added plugins do not start processing on their own.
    host.set_active(pid, bool(p.get("active", True)))
    info = host.get_plugin_info(pid)
    return {
        "cfg_id": cfg_id,
        "ok": True,
        "name": info["name"] or os.path.basename(path) or label or "",
        "has_ui": bool(info["hints"] & PLUGIN_HAS_CUSTOM_UI),
        "params": param_dump(pid),
    }


last_latency = None


def report_latency(force=False):
    global last_latency
    if _get_latency is None:
        return
    plugins = []
    for pid, cfg_id in enumerate(rack):
        try:
            frames = int(_get_latency(host.handle, pid))
        except Exception:
            frames = 0
        plugins.append({"cfg_id": cfg_id, "frames": frames})
    try:
        rate = float(host.get_sample_rate())
    except Exception:
        rate = 0.0
    current = (rate, tuple((p["cfg_id"], p["frames"]) for p in plugins))
    if force or current != last_latency:
        last_latency = current
        send({"reply": "latency", "sample_rate": rate, "plugins": plugins})


def cmd_load(msg):
    results = [load_one(p) for p in msg.get("plugins", [])]
    send({"reply": "loaded", "plugins": results})
    report_latency(force=True)


def cmd_add(msg):
    send({"reply": "loaded", "plugins": [load_one(msg["plugin"])]})
    report_latency(force=True)


def cmd_remove(msg):
    cfg_id = msg.get("cfg_id")
    pid = pid_of(cfg_id)
    if pid is not None:
        try:
            host.show_custom_ui(pid, False)
        except Exception:
            pass
        save_state(cfg_id)
        host.remove_plugin(pid)
        rack.pop(pid)
    send({"reply": "removed", "cfg_id": cfg_id})
    report_latency(force=True)


def cmd_reorder(msg):
    wanted = [c for c in msg.get("cfg_ids", []) if c in rack]
    wanted += [c for c in rack if c not in wanted]
    for target, cfg_id in enumerate(wanted):
        current = rack.index(cfg_id)
        if current != target:
            # Carla swaps ids along with positions.
            host.switch_plugins(target, current)
            rack[target], rack[current] = rack[current], rack[target]
    send({"reply": "order", "cfg_ids": list(rack)})
    report_latency(force=True)


def handle(msg):
    cmd = msg.get("cmd")
    if cmd == "load":
        cmd_load(msg)
    elif cmd == "add":
        cmd_add(msg)
    elif cmd == "remove":
        cmd_remove(msg)
    elif cmd == "reorder":
        cmd_reorder(msg)
    elif cmd == "set":
        pid = pid_of(msg.get("cfg_id"))
        if pid is not None:
            host.set_parameter_value(pid, int(msg["param"]), float(msg["value"]))
    elif cmd == "active":
        pid = pid_of(msg.get("cfg_id"))
        if pid is not None:
            host.set_active(pid, bool(msg["on"]))
    elif cmd == "show_ui":
        pid = pid_of(msg.get("cfg_id"))
        if pid is not None:
            host.show_custom_ui(pid, bool(msg.get("on", True)))
    elif cmd == "quit":
        raise SystemExit(0)


buf = b""
next_latency_poll = 0.0
try:
    while True:
        host.engine_idle()
        now = time.monotonic()
        if now >= next_latency_poll:
            # Plugins may change their latency at any time (lookahead
            # settings, sample rate changes).
            next_latency_poll = now + 1.0
            report_latency()
        ready, _, _ = select.select([0], [], [], 0.03)
        if not ready:
            continue
        chunk = os.read(0, 65536)
        if not chunk:
            break  # Crossfade went away
        buf += chunk
        while b"\n" in buf:
            line, buf = buf.split(b"\n", 1)
            if not line.strip():
                continue
            try:
                handle(json.loads(line))
            except SystemExit:
                raise
            except Exception as e:
                send({"reply": "error", "error": str(e)})
finally:
    # A second SIGTERM (Crossfade's own death signal arriving after a rack
    # rebuild's) must not cut the state saves short; a hang in here is
    # ended by the watchdog (default SIGALRM action: terminate).
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    signal.signal(signal.SIGALRM, signal.SIG_DFL)
    signal.alarm(SHUTDOWN_WATCHDOG)
    for cfg_id in list(rack):
        save_state(cfg_id)
    try:
        host.engine_close()
    except Exception:
        pass
