#!/usr/bin/env python3
"""Label a recorded touch session and score raw-touch palm rejection against it.

A session (settings: "Record touch sessions…", saved in
Android/data/<package>/files/touchlog/session-*.txt) has the touchscreen node's raw contacts
(R lines) next to what Android delivered (A lines), i.e. the tablet's own Wacom palm
rejection. Every raw contact gets a label from Android's verdict:

  finger   Android delivered it as a finger and never cancelled it
  palm     Android delivered it but flagged it (TOOL_TYPE_PALM, FLAG_CANCELED, ACTION_CANCEL)
  dropped  Android never delivered it (with the pen away: rejected; with the pen near: the
           tablet turns touch off while the pen is in range, so that says nothing)

Then it replays the raw contacts through a port of Inkwire's knuckle rules (KnuckleParams in
PalmClassifier.kt, defaults or --params "key=value ...") and prints how they agree.

  python3 touchsession.py session-20261218-130000.txt [--csv contacts.csv] [--params "chainMs=80"]
"""
import argparse
import csv
import math
import sys
from collections import Counter, defaultdict

TOOL_FINGER, TOOL_STYLUS, TOOL_ERASER, TOOL_PALM = 1, 2, 4, 5
FLAG_CANCELED = 0x20
MATCH_MM = 6.0      # an Android pointer this close to a raw contact, at about the same time, is it
MATCH_US = 25_000

DEFAULTS = dict(on=1, window=40, minTap=40, chainMs=60, chainMm=12.0, majorMin=0, majorMax=0,
                penRest=500, jitterPath=0.0, straight=0.5)
PANEL_DEFAULTS = {"NVTCapacitiveTouchScreen": dict(majorMin=4, majorMax=7)}


class Raw:
    def __init__(self, key, t):
        self.key, self.start, self.end = key, t, None
        self.s = []  # (t, vx, vy, major)

    @property
    def life_ms(self):
        return ((self.end or self.s[-1][0]) - self.start) / 1000


class Ptr:
    def __init__(self, pid, t, tool):
        self.pid, self.start, self.end, self.tools = pid, t, None, {tool}
        self.s = []  # (t, x, y)
        self.cancelled = False


def parse(path):
    px_per_mm, panel = 0.0, ""
    raws, open_raw = [], {}
    ptrs, open_ptr = [], {}
    pen = []  # (t, state) state: 'touch', 'hover', 'away'
    pen_state = "away"
    for line in open(path, errors="replace"):
        p = line.split()
        if not p:
            continue
        if p[0] == "#":
            if "pxPerMm" in p:
                px_per_mm = float(p[p.index("pxPerMm") + 1])
            if "panel" in p:
                panel = line.split("panel", 1)[1].strip().strip('"')
            continue
        if p[0] == "M":
            if len(p) > 3 and p[2] == "axes" and '"' in line:
                panel = line.split('"')[1]
            continue
        if p[0] == "R":
            t, dev, cid, down = int(p[1]), int(p[2]), int(p[3]), int(p[4])
            key = (dev, cid)
            vx, vy, major = float(p[11]), float(p[12]), int(p[7])
            r = open_raw.get(key)
            if down:
                if r is None:
                    r = open_raw[key] = Raw(key, t)
                    raws.append(r)
                r.s.append((t, vx, vy, major))
            elif r is not None:
                r.end = t
                del open_raw[key]
            continue
        if p[0] != "A":
            continue
        t, action, aid, n = int(p[1]), p[2], int(p[3]), int(p[4])
        flags = int(p[5 + 7 * n])
        for k in range(n):
            q = p[5 + 7 * k: 12 + 7 * k]
            pid, tool, x, y = int(q[0]), int(q[1]), float(q[2]), float(q[3])
            if tool in (TOOL_STYLUS, TOOL_ERASER):
                st = pen_state
                if action in ("down", "pdown") and pid == aid or action == "move" and pen_state == "touch":
                    st = "touch"
                elif action in ("henter", "hmove"):
                    st = "hover"
                elif action == "hexit":
                    st = "away"
                elif action in ("up", "pup", "cancel") and pid == aid:
                    st = "hover"
                if st != pen_state:
                    pen_state = st
                    pen.append((t, st))
                continue
            ptr = open_ptr.get(pid)
            if ptr is None and action not in ("up", "pup", "cancel"):
                ptr = open_ptr[pid] = Ptr(pid, t, tool)
                ptrs.append(ptr)
            if ptr is None:
                continue
            ptr.tools.add(tool)
            ptr.s.append((t, x, y))
            ending = action == "cancel" or (action in ("up", "pup") and pid == aid)
            if ending:
                ptr.end = t
                ptr.cancelled = ptr.cancelled or action == "cancel" or bool(flags & FLAG_CANCELED)
                del open_ptr[pid]
    return raws, ptrs, pen, px_per_mm or 1.0, panel


def pen_at(pen, t):
    st = "away"
    for tt, s in pen:
        if tt > t:
            break
        st = s
    return st


def next_pen_touch(pen, t):
    for tt, s in pen:
        if tt >= t and s == "touch":
            return tt
    return None


def label(raws, ptrs, px_per_mm):
    tol = MATCH_MM * px_per_mm
    for r in raws:
        hit = None
        for ptr in ptrs:
            if ptr.start > (r.end or r.s[-1][0]) + MATCH_US or (ptr.end or ptr.s[-1][0]) < r.start - MATCH_US:
                continue
            for (t, x, y, _) in r.s[:: max(1, len(r.s) // 8)]:
                near = min(ptr.s, key=lambda q: abs(q[0] - t))
                if abs(near[0] - t) <= MATCH_US and math.hypot(near[1] - x, near[2] - y) <= tol:
                    hit = ptr
                    break
            if hit:
                break
        if hit is None:
            r.label = "dropped"
        elif hit.cancelled or TOOL_PALM in hit.tools:
            r.label = "palm"
        else:
            r.label = "finger"


def replay(raws, pen, px_per_mm, k):
    """Port of PalmClassifier's knuckle rules (raw mode); returns a reason per contact or None."""
    mm = 1.0 / px_per_mm
    lifts = []  # (t_us, x_mm, y_mm)
    events = sorted([(r.start, 0, r) for r in raws] + [((r.end or r.s[-1][0]), 1, r) for r in raws],
                    key=lambda e: (e[0], e[1]))
    for t, kind, r in events:
        if kind == 0:
            x, y = r.s[0][1] * mm, r.s[0][2] * mm
            r.chained = any(0 <= t - lt <= k["chainMs"] * 1000 and math.hypot(lx - x, ly - y) <= k["chainMm"]
                            for lt, lx, ly in lifts)
        else:
            lifts.append((t, r.s[-1][1] * mm, r.s[-1][2] * mm))
    for r in raws:
        win = [q for q in r.s if q[0] - r.start < k["window"] * 1000]
        maj = max((q[3] for q in win), default=-1)
        why = None
        if r.chained:
            why = "chain"
        elif r.life_ms < k["minTap"]:
            why = "flicker"
        elif k["majorMin"] and 0 <= maj < k["majorMin"]:
            why = "small"
        elif k["majorMax"] and maj > k["majorMax"]:
            why = "big"
        elif k["jitterPath"] > 0 and len(win) > 1:
            path = sum(math.hypot(b[1] - a[1], b[2] - a[2]) for a, b in zip(win, win[1:])) * mm
            net = math.hypot(win[-1][1] - win[0][1], win[-1][2] - win[0][2]) * mm
            if path >= k["jitterPath"] and net < path * k["straight"]:
                why = "jitter"
        if why is None and k["penRest"] > 0:
            pt = next_pen_touch(pen, r.start)
            if pt is not None and pt < (r.end or r.s[-1][0]) and pt - r.start <= k["penRest"] * 1000:
                why = "pen"
        r.why = why if k["on"] else None
        r.max_major = maj


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("session")
    ap.add_argument("--csv", help="write one row per raw contact here")
    ap.add_argument("--params", default="", help='knuckle thresholds as in the app, e.g. "chainMs=80 majorMax=8"')
    a = ap.parse_args()

    raws, ptrs, pen, px_per_mm, panel = parse(a.session)
    raws = [r for r in raws if r.s]
    k = dict(DEFAULTS)
    k.update(PANEL_DEFAULTS.get(panel, {}))
    for tok in a.params.replace(",", " ").split():
        key, _, v = tok.partition("=")
        if key not in k:
            sys.exit(f"unknown parameter {key}")
        k[key] = type(k[key])(float(v))
    label(raws, ptrs, px_per_mm)
    replay(raws, pen, px_per_mm, k)

    print(f"panel {panel!r}, {px_per_mm:.2f} px/mm, {len(raws)} raw contacts, {len(ptrs)} Android touches")
    print("params", " ".join(f"{x}={y}" for x, y in k.items()))
    groups = defaultdict(Counter)
    for r in raws:
        r.pen = pen_at(pen, r.start)
        groups[(r.label, r.pen)]["rejected" if r.why else "kept"] += 1
        if r.why:
            groups[(r.label, r.pen)][r.why] += 1
    print(f"{'tablet says':<10} {'pen':<6} {'n':>5} {'kept':>5} {'rejected':>8}  by rule")
    for (lab, p), c in sorted(groups.items()):
        n = c["kept"] + c["rejected"]
        rules = ", ".join(f"{w} {c[w]}" for w in ("chain", "flicker", "small", "big", "jitter", "pen") if c[w])
        print(f"{lab:<10} {p:<6} {n:>5} {c['kept']:>5} {c['rejected']:>8}  {rules}")
    f_all = [r for r in raws if r.label == "finger"]
    p_all = [r for r in raws if r.label == "palm" or r.label == "dropped" and r.pen == "away"]
    if f_all:
        print(f"fingers kept: {sum(not r.why for r in f_all)}/{len(f_all)}")
    if p_all:
        print(f"tablet-rejected contacts also rejected here: {sum(bool(r.why) for r in p_all)}/{len(p_all)}")
    print("(dropped with the pen near says nothing: the tablet turns touch off while the pen is in range)")

    if a.csv:
        with open(a.csv, "w", newline="") as fh:
            w = csv.writer(fh)
            w.writerow(["start_us", "life_ms", "samples", "max_major_window", "chained", "pen", "label", "rule"])
            for r in raws:
                w.writerow([r.start, round(r.life_ms), len(r.s), r.max_major, int(r.chained), r.pen, r.label, r.why or ""])


if __name__ == "__main__":
    main()
