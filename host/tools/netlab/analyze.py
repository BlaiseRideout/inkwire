"""Summarise runs: analyze.py out/RUN [out/RUN2 ...] [--skip SECONDS]

Frame latency = FRAME_END arrival at the sim - capture time on the host
(same CLOCK_MONOTONIC: exact). Jitter = how much that latency varies
(stddev, p99 - p50) and how irregular frame arrivals are relative to their
capture spacing. Link use = primary bytes/s against the link's rate.
"""
import re, sys, statistics as st, os

def pct(v, p):
    if not v: return float('nan')
    v = sorted(v); i = min(len(v) - 1, max(0, int(round(p / 100 * (len(v) - 1)))))
    return v[i]

def load(run, skip):
    frames, refines, secs, events = [], [], [], []
    for line in open(os.path.join(run, 'sim.csv')):
        f = line.strip().split(',')
        if f[0] == 'frame':
            x = dict(id=int(f[1]), cap=int(f[2]), begin=int(f[3]), end=int(f[4]),
                     bytes=int(f[5]), pyro=int(f[6]), stream=int(f[7]),
                     aux_n=0, aux_missing=0, aux_bytes=0)
            if len(f) >= 12:
                # Striping (§8.3): shown at present_us, after its Wi-Fi part.
                x.update(aux_n=int(f[8]), aux_missing=int(f[9]), end=int(f[10]),
                         aux_bytes=int(f[11]), primary_end=int(f[4]))
            frames.append(x)
        elif f[0] == 'refine':
            refines.append(dict(base=int(f[1]), t=int(f[2]), bytes=int(f[3]), what=f[4]))
        elif f[0] == 'sec':
            secs.append(dict(t=int(f[1]), lossy=int(f[2]), aux=int(f[3]), pri=int(f[4]), stream=int(f[5])))
        elif f[0] == 'event':
            events.append((int(f[1]), f[2]))
    if not frames: return None
    t0 = frames[0]['end'] + skip * 1e6
    frames = [x for x in frames if x['end'] >= t0]
    refines = [x for x in refines if x['t'] >= t0]
    secs = [x for x in secs if x['t'] >= t0]
    return frames, refines, secs, events

def host_stats(run, skip):
    pen, rtt, budget, stripe_sec = [], [], [], []
    try:
        lines = [l for l in open(os.path.join(run, 'host.log')) if 'fps sent' in l][int(skip):]
    except FileNotFoundError:
        return {}
    for l in lines:
        m = re.search(r'Pen to desktop ([\d.]+) ms \(max (\d+)\)', l)
        if m: pen.append((float(m[1]), float(m[2])))
        m = re.search(r'Striping (\d+) of (\d+) frames', l)
        if m: stripe_sec.append('S')
        elif 'Striping paused' in l: stripe_sec.append('P')
        elif 'Wi-Fi stalling' in l: stripe_sec.append('X')
        elif 'Striping: waiting' in l: stripe_sec.append('-')
        m = re.search(r'Round trip ([\d.]+) ms', l)
        if m: rtt.append(float(m[1]))
        m = re.search(r'\| (?:USB|adb|Wi-Fi|tcp|aoa)[^|]*? (\d+) Mbit/s', l)
        if m: budget.append(float(m[1]))
    return dict(pen=pen, rtt=rtt, est=budget, stripe=''.join(stripe_sec))

def summary(run, skip=3.0, rate_mbit=None):
    d = load(run, skip)
    if d is None: return f'{run}: no frames'
    frames, refines, secs, events = d
    lat = [(x['end'] - x['cap']) / 1e3 for x in frames]
    dur = (frames[-1]['end'] - frames[0]['end']) / 1e6
    fps = (len(frames) - 1) / dur if dur > 0 else 0
    mbit = sum(x['bytes'] for x in frames) * 8 / dur / 1e6 if dur > 0 else 0
    stripe_mbit = sum(x['aux_bytes'] for x in frames) * 8 / dur / 1e6 if dur > 0 else 0
    striped = [x for x in frames if x['aux_n'] > 0]
    # Arrival irregularity: deviation of the arrival gap from the capture gap.
    dev = [abs((b['end'] - a['end']) - (b['cap'] - a['cap'])) / 1e3 for a, b in zip(frames, frames[1:])]
    pyro = sum(1 for x in frames if x['pyro'] > 0)
    big = [x for x in frames if x['bytes'] > 256 * 1024]
    small = [(x['end'] - x['cap']) / 1e3 for x in frames if x['bytes'] < 32 * 1024]
    app = [r for r in refines if r['what'] in ('applied', 'partial')]
    stale = [r for r in refines if r['what'] == 'stale']
    aux_mbit = sum(s['aux'] for s in secs) * 8 / max(1, len(secs)) / 1e6
    lossy = [s['lossy'] for s in secs]
    h = host_stats(run, skip)
    out = [f'{os.path.basename(run)}: {len(frames)} frames over {dur:.1f} s, {fps:.1f} fps, '
           f'{mbit:.0f} Mbit/s primary' + (f' ({mbit / rate_mbit * 100:.0f}% of {rate_mbit:.0f})' if rate_mbit else '')
           + (f', {aux_mbit:.0f} Mbit/s Wi-Fi assist' if aux_mbit else '')
           + (f' (of which {stripe_mbit:.0f} striped frame parts)' if stripe_mbit else ''),
           f'  capture→arrival ms: p50 {pct(lat,50):.1f}  p90 {pct(lat,90):.1f}  p99 {pct(lat,99):.1f}  max {max(lat):.1f}  '
           f'(jitter: sd {st.pstdev(lat):.1f}, p99-p50 {pct(lat,99)-pct(lat,50):.1f})',
           f'  arrival-gap deviation ms: p50 {pct(dev,50):.2f}  p99 {pct(dev,99):.2f}  max {max(dev) if dev else 0:.1f}']
    if striped:
        sl = [(x['end'] - x['cap']) / 1e3 for x in striped]
        wait = [(x['end'] - x['primary_end']) / 1e3 for x in striped]
        miss = [x for x in striped if x['aux_missing']]
        out.append(f'  striped frames {len(striped)} ({len(striped)*100/len(frames):.0f}%), '
                   f'Wi-Fi share {sum(x["aux_bytes"] for x in striped)*100/max(1,sum(x["aux_bytes"]+x["bytes"] for x in striped)):.0f}% of their bytes, '
                   f'missed deadline {len(miss)}; latency p50 {pct(sl,50):.1f} p99 {pct(sl,99):.1f} ms; '
                   f'wait for Wi-Fi part after USB part p50 {pct(wait,50):.1f} p99 {pct(wait,99):.1f} ms')
    if small:
        out.append(f'  small frames (<32 KB, n={len(small)}) ms: p50 {pct(small,50):.1f}  p99 {pct(small,99):.1f}')
    if big:
        out.append(f'  big frames (>256 KB, n={len(big)}) mean {st.mean(x["bytes"] for x in big)/1024:.0f} KB')
    if pyro or refines:
        out.append(f'  PyroWave frames {pyro} ({pyro*100/len(frames):.0f}%), refines applied {len(app)} '
                   f'({sum(r["bytes"] for r in app)/1e6:.1f} MB), stale {len(stale)} ({sum(r["bytes"] for r in stale)/1e6:.1f} MB)')
    if lossy:
        out.append(f'  lossy cells: mean {st.mean(lossy):.0f}, max {max(lossy)}, seconds fully lossless {sum(1 for l in lossy if l == 0)}/{len(lossy)}')
    if h.get('pen'):
        out.append(f'  pen→host ms (host, per-second mean): p50 {pct([p[0] for p in h["pen"]],50):.1f}  worst-second mean {max(p[0] for p in h["pen"]):.1f}  max {max(p[1] for p in h["pen"]):.0f}')
    if h.get('est'):
        out.append(f'  host link estimate Mbit/s: min {min(h["est"]):.0f} median {pct(h["est"],50):.0f} max {max(h["est"]):.0f}')
    if h.get('stripe'):
        out.append(f'  host striping per second (S=on P=paused X=Wi-Fi stalled): {h["stripe"]}')
    ev = [e for e in events if e[1] not in ('connect',)]
    if ev:
        t0 = events[0][0]
        out.append('  events: ' + ', '.join(f'{(t - t0) / 1e6:.1f}s {w}' for t, w in ev))
    return '\n'.join(out)

if __name__ == '__main__':
    args = sys.argv[1:]
    skip = 3.0
    rate = None
    if '--skip' in args:
        i = args.index('--skip'); skip = float(args[i + 1]); del args[i:i + 2]
    if '--rate' in args:
        i = args.index('--rate'); rate = float(args[i + 1]); del args[i:i + 2]
    for r in args:
        print(summary(r, skip, rate))
