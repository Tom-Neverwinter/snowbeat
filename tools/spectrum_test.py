"""Frequency spectrum of what Snowbeat sends to the output: about a minute, on the PC, no loudspeaker needed.

    python tools/spectrum_test.py [--song FILE ...] [--keep FOLDER]

Test tones go through the app's own code (decoder, gain, resampler, equalizer, limiter: the test `render` in
crates/core/src/engine.rs) and what comes out is measured. Needs ffmpeg (it makes the MP3, AAC... files and decodes them
too, for comparison), numpy and cargo. Exit code 1 if anything is over its limit.

How to read the output
    response    how loud each frequency comes out, in dB against what went in: 0 is untouched, -3 is clearly weaker
    rest        everything that comes out but wasn't put in (distortion, noise, false tones), in dB under the music:
                -100 is far below hearing, -60 may be heard in quiet music, -40 can be heard
    codecs      against ffmpeg decoding the same file, since MP3 and AAC change the sound themselves
    --song      real songs against ffmpeg: difference per frequency region, and all that differs

When something looks wrong: --keep leaves the .wav files that went in and the .f32 files (raw 32-bit float stereo) that
came out; Audacity opens those with File > Import > Raw Data.
"""
import argparse, json, os, shutil, subprocess, sys, tempfile
from concurrent.futures import ThreadPoolExecutor
import numpy as np

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
RATES = [44100, 48000, 96000, 192000]
# about 12 tones an octave from 20 Hz, whole Hz, so that one second holds whole cycles of each and nothing smears
TONES = sorted({round(20 * 2 ** (i / 12)) for i in range(120)} | {15000, 16000, 18000, 19000, 20000})
SECONDS = 60  # of each song: enough to tell, and quick
OVER = (23000, 24500, 25000, 27000, 30000, 35000, 41000, 47000, 61000, 90000)
EQ_BANDS = [31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000]
bad = []


def db(x):
    return 20 * np.log10(np.maximum(np.abs(x), 1e-12))


def check(what, ok, text):
    print(f"  {'ok  ' if ok else 'FAIL'} {what:<34} {text}")
    if not ok:
        bad.append(what)


def tones(rate, freqs, peak, secs=4):
    """All `freqs` at the same level, at phases that keep the sum's peaks low; the loudest sample is `peak`."""
    t = np.arange(rate) / rate
    x = sum(np.sin(2 * np.pi * f * t + np.pi * i * i / len(freqs)) for i, f in enumerate(freqs))
    return np.tile(x * peak / np.max(np.abs(x)), secs)


def write_wav(path, rate, x):
    """32-bit float stereo; ffmpeg would do, but this is exact."""
    data = np.repeat(np.asarray(x, "<f4")[:, None], 2, 1).tobytes()
    head = b"RIFF" + (36 + len(data)).to_bytes(4, "little") + b"WAVEfmt " + (16).to_bytes(4, "little")
    head += (3).to_bytes(2, "little") + (2).to_bytes(2, "little") + rate.to_bytes(4, "little") + (rate * 8).to_bytes(4, "little")
    open(path, "wb").write(head + (8).to_bytes(2, "little") + (32).to_bytes(2, "little") + b"data" + len(data).to_bytes(4, "little") + data)


def spectrum(y, rate):
    """Level of each whole Hz, from one second in the middle (a tone of level 1 gives 1)."""
    at = len(y) // 2 - rate // 2
    return np.abs(np.fft.rfft(y[at:at + rate])) * 2 / rate


def rest_db(spec, freqs, top=20000):
    """What isn't the tones, up to 20 kHz, against them."""
    keep = np.ones(len(spec), bool)
    keep[[f for f in freqs if f < len(spec)]] = False
    keep[:10] = keep[top + 1:] = False
    return 10 * np.log10(max(np.sum(spec[keep] ** 2), 1e-24) / np.sum(spec[[f for f in freqs if f <= top]] ** 2))


def eq_db(f, rate, gains, bass, treble):
    """What the equalizer should do, from the formulas it is built on (RBJ Audio EQ Cookbook), worked out anew here."""
    z = np.exp(-2j * np.pi * np.asarray(f, float) / rate)
    total = np.zeros(len(f))
    for f0, g in zip(EQ_BANDS, gains):
        if abs(g) >= 0.05 and f0 < rate * 0.45:
            a, w = 10 ** (g / 40), 2 * np.pi * f0 / rate
            al, c = np.sin(w) / (2 * np.sqrt(2)), -2 * np.cos(w)
            total += db(((1 + al * a) + c * z + (1 - al * a) * z * z) / ((1 + al / a) + c * z + (1 - al / a) * z * z))
    for g, f0, s in ((bass, 100, 1), (treble, 10000, -1)):
        if abs(g) >= 0.05:
            a, w = 10 ** (g / 40), 2 * np.pi * f0 / rate
            q, c, p, m = np.sqrt(a) * np.sin(w) * np.sqrt(2), np.cos(w), a + 1, a - 1
            top = a * (p - s * m * c + q) + s * 2 * a * (m - s * p * c) * z + a * (p - s * m * c - q) * z * z
            total += db(top / ((p + s * m * c + q) - s * 2 * (m + s * p * c) * z + (p + s * m * c - q) * z * z))
    return total


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--song", nargs="+", default=[])
    ap.add_argument("--keep")
    a = ap.parse_args()
    tmp = a.keep or tempfile.mkdtemp(prefix="snowbeat-spectrum-")
    os.makedirs(tmp, exist_ok=True)
    at = lambda name: os.path.join(tmp, name).replace("\\", "/")
    jobs = {}

    def job(name, song, rate=0, gain=0, eq=""):
        jobs[name] = f"{song}|{at(name + '.f32')}|{rate}|{gain}|{eq}"

    ffmpeg = lambda *x: subprocess.run(["ffmpeg", "-y", "-loglevel", "error", *map(str, x)], check=True)

    for r in RATES:
        write_wav(at(f"flat{r}.wav"), r, tones(r, TONES, 0.5))
        job(f"flat{r}", at(f"flat{r}.wav"))
    for level in (-60, -20, -3, -0.5, 0):
        write_wav(at(f"sine{level}.wav"), 44100, tones(44100, [997], 10 ** (level / 20)))
        job(f"sine{level}", at(f"sine{level}.wav"))
    write_wav(at("full.wav"), 44100, tones(44100, TONES, 1.0))
    job("full", at("full.wav"))
    job("boost", at("full.wav"), gain=6)
    eqs = {"Bass": ([6, 5, 4, 2, 0, 0, 0, 0, 0, 0], 0, 0), "Rock": ([4, 3, 2, 0, -1, -1, 1, 3, 4, 4], 0, 0), "shelves": ([0] * 10, 5, -5)}
    for r in (44100, 96000):
        write_wav(at(f"low{r}.wav"), r, tones(r, TONES, 0.15))  # quiet: the boosts stay clear of the limiter
        for name, (g, b, t) in eqs.items():
            job(f"eq{name}{r}", at(f"low{r}.wav"), eq=f"1;{','.join(map(str, g))};{b};{t}")
    moves = [(44100, 48000), (48000, 44100), (96000, 48000), (96000, 44100), (192000, 48000)]
    for x, y in moves:
        job(f"rs{x}_{y}", at(f"flat{x}.wav"), rate=y)
        if x > y:  # tones the new rate can't hold: they must go, not come back as false ones
            over = [f for f in OVER if y / 2 < f < x / 2]
            if over:
                write_wav(at(f"over{x}_{y}.wav"), x, tones(x, over, 0.5))
                job(f"over{x}_{y}", at(f"over{x}_{y}.wav"), rate=y)
    codecs = {"flac.flac": ["-c:a", "flac", "-sample_fmt", "s32"], "alac.m4a": ["-c:a", "alac", "-sample_fmt", "s32p"], "mp3_320.mp3": ["-b:a", "320k"],
              "mp3_128.mp3": ["-b:a", "128k"], "aac_256.m4a": ["-c:a", "aac", "-b:a", "256k"], "vorbis.ogg": ["-c:a", "libvorbis", "-q:a", "8"],
              "opus.opus": ["-c:a", "libopus", "-b:a", "256k"]}
    refs = [(at(n), at(n + ".ref"), n) for n in codecs]
    for i, s in enumerate(a.song):
        refs.append((s, at(f"song{i}.ref"), f"song{i}"))

    def make(ref):
        song, out, name = ref
        if name in codecs:
            ffmpeg("-i", at("flat48000.wav" if name == "opus.opus" else "flat44100.wav"), *codecs[name], song)
        # mono on both sides at full level, as the app does; ffmpeg's own way makes it 3 dB quieter
        one = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "a:0", "-show_entries", "stream=channels", "-of", "csv=p=0", song], capture_output=True, text=True).stdout.strip().strip(",") == "1"
        ffmpeg("-i", song, *(["-af", "pan=stereo|c0=c0|c1=c0"] if one else ["-ac", 2]), "-t", SECONDS, "-f", "f32le", out)

    with ThreadPoolExecutor(4) as pool:
        list(pool.map(make, refs))
        for song, _, name in refs:
            job(name, song)
        built = subprocess.run(["cargo", "test", "--release", "-p", "player-core", "--lib", "--no-run", "--message-format=json"], cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True)
        exe = next(e for e in (json.loads(x).get("executable") for x in reversed(built.stdout.splitlines())) if e)

        def render(k):
            part = list(jobs.values())[k::4]
            open(at(f"jobs{k}.txt"), "w", encoding="utf-8").write("\n".join(part))
            r = subprocess.run([exe, "--ignored", "--exact", "engine::tests::render"], cwd=ROOT, env={**os.environ, "RENDER": at(f"jobs{k}.txt"), "SECONDS": str(SECONDS)}, capture_output=True, text=True)
            if r.returncode:
                sys.exit(r.stdout + r.stderr)

        list(pool.map(render, range(4)))
    stereo = lambda path: np.fromfile(path, "<f4").reshape(-1, 2).astype(float)
    got = lambda name: stereo(at(name + ".f32"))[:, 0]
    idx = np.array(TONES)

    print("Response, no equalizer (20 Hz to 20 kHz)")
    for r in RATES:
        put, out = spectrum(tones(r, TONES, 0.5), r), spectrum(got(f"flat{r}"), r)
        d = db(out[idx] / put[idx])
        rest = rest_db(out, TONES)
        check(f"{r} Hz", np.max(np.abs(d)) < 0.01 and rest < -120, f"{d.min():+.4f} to {d.max():+.4f} dB, rest {rest:.0f} dB")
    print("One 997 Hz tone, by level (0 dB = full scale)")
    for level, limit in ((-60, -80), (-20, -120), (-3, -120), (-0.5, -120), (0, -120)):
        s = spectrum(got(f"sine{level}"), 44100)
        rest = rest_db(s, [997])
        check(f"{level} dB", rest < limit, f"comes out at {db(s[997]):+.2f} dB, rest {rest:.0f} dB")
    print("Busy sound with peaks at full scale, and the same turned up 6 dB (the limiter at work)")
    for name, limit in (("full", -120), ("boost", -15)):
        s, y = spectrum(got(name), 44100), got(name)
        d = db(s[idx] / spectrum(tones(44100, TONES, 1.0), 44100)[idx])
        rest = rest_db(s, TONES)
        check(name, rest < limit and np.max(np.abs(y)) <= 1, f"{d.min():+.2f} to {d.max():+.2f} dB, rest {rest:.0f} dB, peak {np.max(np.abs(y)):.3f}")
    print("Equalizer against its formulas")
    for r in (44100, 96000):
        put = spectrum(tones(r, TONES, 0.15), r)
        for name, e in eqs.items():
            s = spectrum(got(f"eq{name}{r}"), r)
            off = db(s[idx] / put[idx]) - eq_db(TONES, r, *e)
            rest = rest_db(s, TONES)
            check(f"{name}, {r} Hz", np.max(np.abs(off)) < 0.02 and rest < -110, f"off by {np.max(np.abs(off)):.4f} dB at most, rest {rest:.0f} dB")
    print("In-app resampler")
    for x, y in moves:
        s = spectrum(got(f"rs{x}_{y}"), y)
        d = db(s[idx] / spectrum(tones(x, TONES, 0.5), x)[idx])
        level = {f: d[TONES.index(f)] for f in (15000, 18000, 19000, 20000)}
        rest = rest_db(s, TONES)
        check(f"{x} to {y}", np.max(np.abs(d[idx <= 18000])) < 0.1 and rest < -80, ", ".join(f"{f // 1000}k {v:+.2f}" for f, v in level.items()) + f" dB, rest {rest:.0f} dB")
        if f"over{x}_{y}" in jobs:
            s = spectrum(got(f"over{x}_{y}"), y)
            left = db(np.max(s[10:20001]) / np.max(spectrum(tones(x, [f for f in OVER if y / 2 < f < x / 2], 0.5), x)))
            check("  tones it can't hold", left < -80, f"strongest false tone below 20 kHz {left:.0f} dB")

    print("Codecs and songs against ffmpeg")
    edges = [20 * 2 ** (i / 3) for i in range(31)]
    for _, ref, name in refs:
        y, z = stereo(at(name + ".f32")), stereo(ref)
        rate = 48000 if name == "opus.opus" else 44100
        if name.startswith("song"):
            info = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "a:0", "-show_entries", "stream=sample_rate", "-of", "csv=p=0", refs[len(codecs) + int(name[4:])][0]], capture_output=True, text=True)
            rate = int(info.stdout.strip().strip(","))
        m = min(len(y), len(z)) // 2
        n = min(m, rate * 30)
        # the two may start a little apart (the limiter's 2 ms, encoder padding): line them up on the middle
        p, q = y[m - n // 2:m - n // 2 + n], z[m - n // 2:m - n // 2 + n]
        size = 2 ** int(np.ceil(np.log2(2 * n)))
        c = np.fft.irfft(np.fft.rfft(p[:, 0], size) * np.conj(np.fft.rfft(q[:, 0], size)), size)
        shift = int(np.argmax(c))
        shift -= size if shift > size // 2 else 0
        p, q = (p[shift:], q[:n - shift]) if shift >= 0 else (p[:n + shift], q[-shift:])
        w = np.hanning(len(p))[:, None]
        P, Q = np.fft.rfft(p * w, axis=0), np.fft.rfft(q * w, axis=0)
        f = np.fft.rfftfreq(len(p), 1 / rate)
        worst = 0
        for lo, hi in zip(edges, edges[1:]):
            k = (f >= lo) & (f < hi)
            eq = np.sum(np.abs(Q[k]) ** 2, 0)
            if np.all(eq > 1e-9 * np.sum(np.abs(Q) ** 2, 0)):  # regions with nothing in them say nothing
                worst = max(worst, np.max(np.abs(10 * np.log10(np.sum(np.abs(P[k]) ** 2, 0) / eq))))
        g = np.sum(p * q) / np.sum(q * q)
        diff = 10 * np.log10(max(np.sum((p - g * q) ** 2), 1e-30) / np.sum((g * q) ** 2))
        loud = np.mean(np.max(np.abs(q), 1) > 1) * 100
        real = name.startswith("song")
        limit = (0.5, -30) if real else (0.05, -60)  # MP3s can peak over full scale: our limiter's work, not in ffmpeg's
        check(os.path.basename(refs[len(codecs) + int(name[4:])][0])[:34] if real else name, worst < limit[0] and diff < limit[1],
              f"regions within {worst:.3f} dB, all that differs {diff:.0f} dB, level {db(g):+.2f} dB, {shift} samples apart, {loud:.2f}% over full scale")
    if not a.keep:
        shutil.rmtree(tmp)
    print(f"\n{len(bad)} over the limit: {', '.join(bad)}" if bad else "\nAll within limits.")
    sys.exit(bool(bad))


if __name__ == "__main__":
    main()
