"""pixcheck.py RUN: compare the sim's final framebuffer with the screen."""
import sys, os
from PIL import Image, ImageChops
run = sys.argv[1] if os.path.isdir(sys.argv[1]) else os.path.join('/tmp/inkwire-netlab', sys.argv[1])
a = Image.open(os.path.join(run, 'tablet.png')).convert('RGB')
b = Image.open(os.path.join(run, 'screen.png')).convert('RGB')
if a.size != b.size:
    print(f'{os.path.basename(run)}: size differs {a.size} vs {b.size}'); sys.exit(1)
d = ImageChops.difference(a, b)
bbox = d.getbbox()
if not bbox:
    print(f'{os.path.basename(run)}: tablet == screen (pixel-exact)'); sys.exit(0)
data = d.get_flattened_data() if hasattr(d, "get_flattened_data") else d.getdata()
px = sum(1 for p in data if p != (0, 0, 0))
print(f'{os.path.basename(run)}: {px} pixels differ, within {bbox}'); sys.exit(1)
