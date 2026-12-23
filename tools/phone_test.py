"""Power, wake-ups and memory of Snowbeat on a connected phone: about four minutes, nothing to install.

    python tools/phone_test.py [-s <adb device>] [--save NAME] [--against NAME] [--screen-off] [--seconds 10]

For each state (home screen with the app stopped, app open and paused, playing on screen, playing behind the home
screen) it measures the phone's own power meters (Pixels have them; they work while charging), the app's CPU time and
wake-ups by thread, and its memory. Then it skips songs and reopens the window over and over and looks for memory
or threads that don't come back. Ends with FAIL lines (exit code 1) for whatever is over LIMITS.

Needs an unlocked phone with songs in the app's queue. It plays music at the volume the phone is set to, and leaves
the app paused. --screen-off adds playing with the screen off, the state that matters most; the phone then locks.
Power covers the whole phone: compare states and runs, on a phone left alone.

How to read the output
    playing: 900 mW (Display 400, CPU 200, ...)    average power of the whole phone, and its hungriest parts
      app: 20% CPU, 300 wake-ups/s, 130 MB ...     only Snowbeat; 100% is one core kept busy all the time
        engine   1.2%   5.0/s                      its busiest threads: decoding is "engine", drawing "android_main"
    A thread with a low % and many wake-ups still costs battery: each one pulls the CPU out of its sleep.
    AOC is the audio chip: it works while music plays, also in the offloaded (battery saver) mode.

When something looks wrong
    "0 mW"               the phone has no power meters, or Perfetto failed: run the line in measure() by hand
    "unlock the phone"   lock screen on; `adb shell svc power stayon true` keeps it awake while on a charger
    "doesn't play"       open the app and start any song once, so that it has a queue
    a FAIL you expected  the figures in LIMITS and GROWTH are budgets, not physics: raise them on purpose, with a reason
    odd numbers          run it again; the app may have been scanning, or the phone syncing or updating something
    every figure, with all threads and power parts, is kept with --save in targets/phone-test/NAME.json

Which functions use the CPU, while the app plays (the build's llvm-strip takes the names out: for this, put `cp` in its
place in android/build-apk.sh, build and install)
    adb shell simpleperf record --app app.carplayer --call-graph fp -e cpu-clock -f 2000 --duration 30 -o /data/local/tmp/perf.data
    adb shell simpleperf report -i /data/local/tmp/perf.data --comms AAudio_1 --sort dso,symbol
"""
import argparse, json, os, re, subprocess, sys, time

APP = "app.carplayer"
RESULTS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "targets", "phone-test")
# The budget for each state: % of one CPU core, wake-ups a second (all threads together), and MB of memory as Android
# counts it (PSS: the app's own plus its share of what it uses together with other apps). A state goes over: FAIL.
LIMITS = {
    "paused": {"cpu": 12, "wakes": 400, "mb": 260},
    "playing": {"cpu": 35, "wakes": 1200, "mb": 260},
    "behind": {"cpu": 6, "wakes": 150, "mb": 230},
    "screen off": {"cpu": 6, "wakes": 100, "mb": 230},
}
# How much more than before the second stress round may be left after it. The first round fills the caches and isn't
# judged; a leak grows by as much again in the second.
GROWTH = {"mb": 12, "threads": 6}
# Perfetto is Android's own trace recorder. This asks it for the power meters ("rails") and nothing else. adb may read
# files in this folder; anywhere else Android refuses.
TRACE = "/data/misc/perfetto-traces/snowbeat_power"
CONFIG = """buffers { size_kb: 2048 }
duration_ms: %d
data_sources { config { name: "android.power" android_power_config { collect_power_rails: true battery_poll_ms: 1000 } } }
"""


def adb(*a, **k):
    """Runs adb and returns its raw output. Errors are not raised: a failed command just gives empty output."""
    # Git Bash would turn /data/... into C:/Program Files/Git/data/...
    env = dict(os.environ, MSYS_NO_PATHCONV="1")
    r = subprocess.run([ADB, *DEVICE, *a], capture_output=True, env=env, **k)
    return r.stdout


def sh(cmd):
    """Runs a shell command on the phone and returns its text."""
    return adb("shell", cmd).decode("utf-8", "replace").replace("\r", "")


def fields(b):
    """(field number, value) of each field in a protobuf message: whole numbers as int, the rest as bytes.

    Perfetto writes protobuf. The few fields we need don't justify its library: a message is a row of
    <number * 8 + type><value>, where type 0 is a varint (7 bits a byte, lowest first), 1 and 5 are 8 and 4 fixed
    bytes, and 2 is a length followed by that many bytes (text, or another message).
    """
    i = 0

    def varint():
        nonlocal i
        r = s = 0
        while True:
            c = b[i]
            i += 1
            r |= (c & 127) << s
            s += 7
            if c < 128:
                return r

    while i < len(b):
        k = varint()
        w = k & 7
        if w == 0:
            yield k >> 3, varint()
        else:
            n = {1: 8, 5: 4}.get(w) or varint()
            yield k >> 3, b[i : i + n]
            i += n


def rails(trace):
    """Average mW by part of the phone, from a Perfetto trace.

    The trace is a list of packets; those with field 40 (power_rails) hold two things: descriptions (field 1: index = 1,
    rail name = 2, part of the phone = 3) and readings (field 2: index = 1, time in ms = 2, energy = 3). The energy
    counts up in µWs since the phone started, so last minus first, over the time between, is the average power.
    Field numbers: protos/perfetto/trace/power/power_rails.proto in the Perfetto source.
    """
    names, data = {}, {}  # rail index -> part of the phone; rail index -> [(ms, µWs)]
    for _, packet in fields(trace):
        for f, x in fields(packet):
            if f != 40:
                continue
            for g, y in fields(x):
                if g not in (1, 2):
                    continue  # a session number, which we don't need
                d = dict(fields(y))
                if g == 1:
                    names[d.get(1, 0)] = d.get(3, d.get(2, b"?")).decode()
                elif g == 2:
                    data.setdefault(d.get(1, 0), []).append((d[2], d.get(3, 0)))
    out = {}
    for i, v in data.items():
        v.sort()
        ms = v[-1][0] - v[0][0]
        if ms > 0:
            part = re.sub(r"\(.*", "", names.get(i, "?"))  # CPU(BIG), CPU(MID) and CPU(LITTLE) count as CPU
            out[part] = out.get(part, 0) + (v[-1][1] - v[0][1]) / ms  # µWs per ms = mW
    return out


def pid():
    return sh(f"pidof {APP}").strip()


def threads(p):
    """Thread id -> (name, CPU time in ticks of 10 ms, wake-ups), all counted since the thread started.

    From /proc/<pid>/task/<tid>: "stat" has the CPU time as user and system ticks (fields 14 and 15; counted here after
    the ")" that ends the name, as a name may hold spaces), "status" has voluntary_ctxt_switches: how often the thread
    went to sleep by itself, which is how often something woke it.
    """
    out = {}
    text = sh(f"cd /proc/{p}/task && for t in *; do echo \"$t|$(cat $t/comm)|$(cat $t/stat)|$(grep ^vol $t/status)\"; done 2>/dev/null")
    for line in text.splitlines():
        tid, name, stat, vol = (line.split("|") + ["", "", ""])[:4]
        try:
            f = stat.rsplit(")", 1)[1].split()
            out[tid] = (name, int(f[11]) + int(f[12]), int(vol.split()[1]))
        except (IndexError, ValueError):
            pass  # it ended while we looked
    return out


def memory(p):
    """MB from `dumpsys meminfo`: all of it ("mb"), and the parts, as each leaks for its own reasons: native is Rust's
    memory (songs, buffers), java the service and Android's objects, graphics the window's textures (covers)."""
    t = sh(f"dumpsys meminfo {p}")

    def mb(k):
        m = re.search(rf"{k}:?\s+(\d+)", t)
        return round(int(m.group(1)) / 1024, 1) if m else 0

    return {"mb": mb("TOTAL PSS"), "native": mb("Native Heap"), "java": mb("Java Heap"), "graphics": mb("Graphics")}


def measure(state, seconds):
    """Measures the phone as it is now for some seconds, prints the result and returns it.

    Threads are read before and after, and the difference is what they did. The recording of the power meters in
    between is also the wait: perfetto returns when it's done.
    """
    p = pid()  # "" when the app isn't running: then only the phone's power is measured
    before = threads(p) if p else {}
    t0 = time.time()
    adb("shell", f"perfetto --txt -c - -o {TRACE}", input=(CONFIG % (seconds * 1000)).encode())
    after = threads(p) if p else {}
    took = time.time() - t0
    power = rails(adb("exec-out", f"cat {TRACE}"))
    sh(f"rm -f {TRACE}")
    r = {"mw": round(sum(power.values())), "parts": {k: round(v, 1) for k, v in sorted(power.items(), key=lambda x: -x[1])}}
    if p:
        by = {}
        for tid, (name, cpu, wakes) in after.items():
            _, c0, w0 = before.get(tid, (name, 0, 0))  # a new thread started from 0
            c, w = by.get(name, (0, 0))
            by[name] = (c + cpu - c0, w + wakes - w0)
        # name -> [% of a core, wake-ups a second], busiest first
        r["threads"] = {n: [round(c / took, 1), round(w / took, 1)] for n, (c, w) in sorted(by.items(), key=lambda x: -x[1][0] * 1000 - x[1][1]) if c or w}
        r["cpu"] = round(sum(c for c, _ in by.values()) / took, 1)  # 100 ticks of 10 ms in a second is a whole core, so ticks a second are %
        r["wakes"] = round(sum(w for _, w in by.values()) / took)
        r.update(memory(p))
        r["n_threads"] = len(after)
    top = ", ".join(f"{k} {v:.0f}" for k, v in list(r["parts"].items())[:6])
    print(f"\n{state}: {r['mw']} mW ({top})")
    if p:
        print(f"  app: {r['cpu']}% CPU, {r['wakes']} wake-ups/s, {r['mb']} MB (native {r['native']}, java {r['java']}, graphics {r['graphics']}), {r['n_threads']} threads")
        for n, (c, w) in list(r["threads"].items())[:7]:
            print(f"    {n:<18}{c:6.1f}%  {w:7.1f}/s")
    return r


def key(k):
    """Presses a media button (play, pause, next, previous), as headphones would."""
    sh(f"cmd media_session dispatch {k}")


def playing():
    """Whether Android sees Snowbeat's media session as playing (its entry in the list of all apps' sessions)."""
    t = sh("dumpsys media_session")
    i = t.find(f"package={APP}")
    return i >= 0 and "state=PLAYING" in t[i : i + 1500]


def play():
    """Starts the music, or ends the test if it won't start."""
    for _ in range(3):
        if playing():
            return
        key("play")
        time.sleep(3)
    sys.exit("the app doesn't play: is there a song in its queue?")


def open_app():
    sh(f"am start -n {APP}/.MainActivity")
    time.sleep(4)


def home():
    sh("input keyevent KEYCODE_HOME")
    time.sleep(3)


def stress():
    """Two rounds of 40 skips and 12 times out of the app and back in. Memory and threads before, between and after,
    each time with the app paused for a few seconds so that what is only in use for the moment is gone."""
    p = pid()

    def settled():
        key("pause")
        time.sleep(6)
        return dict(memory(p), threads=len(threads(p)))

    rounds = [settled()]
    alive = True
    for _ in range(2):
        play()
        for i in range(40):
            key("next" if i % 4 else "previous")
            time.sleep(0.5)
        for _ in range(12):
            sh(f"input keyevent KEYCODE_HOME; sleep 0.7; am start -n {APP}/.MainActivity >/dev/null; sleep 0.9")
        alive = pid() == p  # another process id: it crashed or Android killed it, and it was started again
        if not alive:
            break
        rounds.append(settled())
    print("\nstress, at the start and after each round" + ("" if alive else " (the app DIED)"))
    for k in rounds[0]:
        print(f"  {k:<9}" + " -> ".join(str(r[k]) for r in rounds))
    return {"rounds": rounds, "alive": alive}


def main():
    global ADB, DEVICE
    sys.stdout.reconfigure(line_buffering=True)  # each result as it comes, also into a file
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("-s", dest="device")
    ap.add_argument("--adb", default="D:/Android/android-sdk/platform-tools/adb.exe" if os.name == "nt" else "adb")
    ap.add_argument("--seconds", type=int, default=10)
    ap.add_argument("--save", help="keep the results under this name (targets/phone-test)")
    ap.add_argument("--against", help="compare with a saved run")
    ap.add_argument("--only-stress", action="store_true", help="skip the power figures")
    ap.add_argument("--screen-off", action="store_true")
    a = ap.parse_args()
    ADB, DEVICE = a.adb, ["-s", a.device] if a.device else []
    if "mDreamingLockscreen=true" in sh("dumpsys window"):
        sys.exit("unlock the phone first")
    if a.seconds < 5:
        sys.exit("--seconds: at least 5, the meters report about once a second")
    print(sh(f"dumpsys package {APP} | grep -m1 versionName").strip(), sh(f"dumpsys package {APP} | grep -m1 lastUpdateTime").strip())

    # the states, from the cheapest up; "home, app stopped" is what the phone uses without us
    res = {}
    if a.only_stress:
        open_app()
        res["stress"] = stress()
        key("pause")
        sys.exit(0)
    sh(f"am force-stop {APP}")
    home()
    res["home, app stopped"] = measure("home, app stopped", a.seconds)
    open_app()
    time.sleep(8)  # the scan at start
    key("pause")
    res["paused"] = measure("paused", a.seconds)
    play()
    time.sleep(3)
    res["playing"] = measure("playing", a.seconds)
    home()
    res["behind"] = measure("behind", a.seconds)
    open_app()
    res["stress"] = stress()
    if a.screen_off:  # last: the phone locks, and nothing after this could open the app
        play()
        sh("input keyevent KEYCODE_SLEEP")
        time.sleep(8)
        res["screen off"] = measure("screen off", a.seconds)
        ok = playing()
        res["screen off"]["still_playing"] = ok
    key("pause")

    # the verdict
    fails = []
    for state, lim in LIMITS.items():
        for k, most in lim.items():
            if state in res and res[state].get(k, 0) > most:
                fails.append(f"{state}: {k} {res[state][k]} is over {most}")
    s = res["stress"]
    if not s["alive"]:
        fails.append("the app died in the stress run")
    for k, most in GROWTH.items():
        if len(s["rounds"]) == 3 and s["rounds"][2][k] - s["rounds"][1][k] > most:
            fails.append(f"stress: {k} grew from {s['rounds'][1][k]} to {s['rounds'][2][k]} in the second round")
    if not res.get("screen off", {}).get("still_playing", True):
        fails.append("the music stopped with the screen off")

    os.makedirs(RESULTS, exist_ok=True)
    if a.against:
        old = json.load(open(os.path.join(RESULTS, a.against + ".json")))
        print(f"\nagainst {a.against}:")
        for state in res:
            if state != "stress" and state in old:
                print(f"  {state:<18}" + "  ".join(f"{k} {old[state].get(k, '-')} -> {res[state].get(k, '-')}" for k in ("mw", "cpu", "wakes", "mb") if k in res[state]))
    if a.save:
        json.dump(res, open(os.path.join(RESULTS, a.save + ".json"), "w"), indent=1)
    print()
    print("\n".join("FAIL " + f for f in fails) or "all within limits")
    sys.exit(bool(fails))


if __name__ == "__main__":
    main()
