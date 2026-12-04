"""Compare runs on what striping is for: big frames (whole frame >= 256 KB).
compare.py RUN... (directories under /tmp/inkwire-netlab or full paths)"""
import sys, os, re
sys.path.insert(0, os.path.dirname(__file__))
from analyze import load, pct, host_stats
print(f'{"run":<18} {"big":>4} {"p50":>5} {"p90":>5} {"p99":>5} {"max":>6}  {"all p99":>7} {"striped":>7} {"missed":>6}  host striping/s')
for r in sys.argv[1:]:
    run = r if os.path.isdir(r) else os.path.join('/tmp/inkwire-netlab', r)
    d = load(run, 3.0)
    if not d: print(r, 'no data'); continue
    fr = d[0]
    big = [(x['end'] - x['cap']) / 1e3 for x in fr if x['bytes'] + x['aux_bytes'] >= 256 * 1024]
    allv = [(x['end'] - x['cap']) / 1e3 for x in fr]
    st = sum(1 for x in fr if x['aux_n'] > 0); miss = sum(1 for x in fr if x['aux_missing'] > 0)
    h = host_stats(run, 3.0)
    print(f'{os.path.basename(run):<18} {len(big):>4} {pct(big,50):5.1f} {pct(big,90):5.1f} {pct(big,99):5.1f} {max(big):6.1f}  {pct(allv,99):7.1f} {st:>7} {miss:>6}  {h.get("stripe","")}')
