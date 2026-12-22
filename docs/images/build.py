#!/usr/bin/env python3
"""Makes the README's pictures, from works in this repository:

    cargo build --release
    npm install --prefix /tmp/alea-three three
    python3 docs/images/build.py            # all of them, or: build.py silk pulse

Needs Pillow, numpy, playwright (with Chrome or Chromium) and ffmpeg. Writes,
next to this file:
  hero.webp        examples/island.alea: islands rising, each time as others
  silk.jpg         examples/silk.alea, four editions with their seeds
  one-field.jpg    one-field.alea: the same field as an image, an object, a sound
  pulse.webp       examples/pulse.alea, three looping editions
  objects.jpg      examples/vase.alea and examples/stones.alea
  gallery.jpg      one edition each of other examples
"""
import http.server, io, os, pathlib, re, subprocess, sys, tempfile, threading, wave

import numpy as np
from PIL import Image, ImageDraw, ImageFont
from playwright.sync_api import sync_playwright

here = pathlib.Path(__file__).resolve().parent
root = here.parent.parent
alea = root / "target" / "release" / "alea"
three = pathlib.Path(os.environ.get("ALEA_THREE", "/tmp/alea-three")) / "node_modules" / "three"
tmp = pathlib.Path(tempfile.mkdtemp())
BLACK, PAPER, RED, GREY = (10, 10, 12), (239, 235, 226), (255, 75, 43), (125, 122, 128)


def mono(size):
    return ImageFont.truetype(str(root / "fonts" / "mono.ttf"), size)


def images_only(src):
    """A work without its other renders (a film, a sound), which take minutes."""
    out, i = [], 0
    for m in re.finditer(r"\brender\s+(\w+)\s*\(", src):
        if m.group(1) == "image" or m.start() < i:
            continue
        depth, j = 0, m.end() - 1
        while True:
            depth += {"(": 1, ")": -1}.get(src[j], 0)
            j += 1
            if depth == 0:
                break
        out.append(src[i:m.start()])
        i = j
    return "".join(out) + src[i:]


def render(work, seed, swap=(), still=False):
    """The files of one edition. `swap` changes the source first, for a size
    or a detail that suits the picture; `still` keeps only the images."""
    src = (root / work).read_text()
    if still:
        src = images_only(src)
    for a, b in swap:
        assert a in src, f"{work}: no {a!r}"
        src = src.replace(a, b)
    out = pathlib.Path(tempfile.mkdtemp(dir=tmp))
    copy = root / work.replace(".alea", ".readme.alea")
    copy.write_text(src)
    try:
        subprocess.run([str(alea), str(copy), "--seed", str(seed), "-o", str(out)], check=True,
                       stdout=subprocess.DEVNULL, stdin=subprocess.DEVNULL)
    finally:
        copy.unlink()
    return sorted(out.iterdir())


def square(path, size):
    return Image.open(path).convert("RGB").resize((size, size), Image.LANCZOS)


def row(tiles, labels, gap=12, label_h=46):
    w, h = tiles[0].size
    out = Image.new("RGB", (len(tiles) * (w + gap) - gap, h + label_h), BLACK)
    d = ImageDraw.Draw(out)
    for k, (t, label) in enumerate(zip(tiles, labels)):
        out.paste(t, (k * (w + gap), 0))
        d.text((k * (w + gap) + 12, h + 10), label, fill=GREY, font=mono(22))
    return out


class Viewer:
    """view.html in a headless browser: draws GLB and STL files, lit."""

    def __enter__(self):
        class Handler(http.server.SimpleHTTPRequestHandler):
            def translate_path(self, path):
                path = path.split("?")[0]
                for prefix, folder in (("/three/", three), ("/fonts/", root / "fonts"), ("/tmp/", tmp)):
                    if path.startswith(prefix):
                        return str(folder / path[len(prefix):])
                return str(here / path.lstrip("/"))

            def log_message(self, *a):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.play = sync_playwright().start()
        self.browser = self.play.chromium.launch(
            executable_path=os.environ.get("CHROME", "/usr/bin/google-chrome"),
            args=["--no-sandbox", "--use-gl=angle", "--use-angle=swiftshader", "--enable-unsafe-swiftshader"])
        self.page = self.browser.new_page(viewport={"width": 1600, "height": 1000})
        self.page.goto(f"http://127.0.0.1:{self.server.server_port}/view.html")
        self.page.wait_for_function("window.ready")
        return self

    def __exit__(self, *a):
        self.browser.close()
        self.play.stop()
        self.server.shutdown()

    def load(self, path):
        url = "/tmp/" + str(path.relative_to(tmp))
        self.page.evaluate("u => load(u)", url)
        return url

    def draw(self, w, h, items, camera, html=""):
        self.page.evaluate("a => draw(...a)", [w, h, items, camera, html])
        png = self.page.screenshot(clip={"x": 0, "y": 0, "width": w, "height": h})
        return Image.open(io.BytesIO(png)).convert("RGB")


def webp(frames, name, ms, quality):
    frames[0].save(here / name, save_all=True, append_images=frames[1:], duration=ms, loop=0,
                   quality=quality, method=6)


def smooth(u):
    u = min(max(u, 0), 1)
    return u * u * u * (u * (6 * u - 15) + 10)


def hero(view, still=False):
    """A sea of islands: a wave crosses it, each island sinks and comes back
    as another edition; a second wave brings the first ones back."""
    w, h, columns, rows, count = 1600, 700, 7, 4, 120
    places = [(c, r) for r in range(rows) for c in range(columns)]
    models = [view.load(render("examples/island.alea", 40 + k, [("resolution: 256", "resolution: 160")])[0])
              for k in range(2 * len(places))]
    title = ('<div style="inset:0;background:linear-gradient(90deg,#0a0a0c 24%,#0a0a0ce6 36%,#0a0a0c00 56%)"></div>'
             '<div style="left:84px;top:210px;font-size:150px;letter-spacing:-6px">alea<span class="red">~</span></div>'
             '<div style="left:94px;top:408px;font-size:30px">code that paints.</div>'
             '<div style="left:94px;top:452px;font-size:30px" class="dim">every run, a new edition.</div>')
    frames = []
    for f in range(0, count, count if still else 1):
        u = (f + 0.5) / count
        items = []
        for k, (c, r) in enumerate(places):
            delay = 0.26 * (c + 0.6 * r) / (columns + 0.6 * rows)
            first, second = (u - 0.06 - delay) / 0.16, (u - 0.56 - delay) / 0.16
            model, rise = k, 1
            for start, before, after in ((first, k, k + len(places)), (second, k + len(places), k)):
                if start > 0:
                    model = before if start < 0.5 else after
                    rise = 1 if start > 1 else abs(2 * smooth(start) - 1)
            items.append(dict(url=models[model], x=(c - 2.1) * 1.27 + (r % 2) * 0.5, z=(r - 1.6) * 1.35,
                              scale=1.06, turn=35, rise=rise))
        frames.append(view.draw(w, h, items, dict(elev=42, dist=9.6, look=0), title))
    if still:
        return frames[0]
    webp(frames, "hero.webp", 60, 72)


def silk(view):
    seeds = [2, 5, 4, 1]
    tiles = [square(render("examples/silk.alea", s)[0], 480) for s in seeds]
    row(tiles, [f"--seed {s}" for s in seeds]).save(here / "silk.jpg", quality=90)


def one_field(view):
    seed, size = 1, 600
    files = {p.suffix: p for p in render("docs/images/one-field.alea", seed)}
    image = square(files[".png"], size)
    thing = view.draw(size, size, [dict(url=view.load(files[".glb"]), scale=1, turn=35)],
                      dict(elev=38, dist=3.5, look=0.02))
    with wave.open(str(files[".wav"])) as f:
        pcm = np.frombuffer(f.readframes(f.getnframes()), "<i2").reshape(-1, f.getnchannels()).mean(1) / 32768
    sound = Image.new("RGB", (size, size), BLACK)
    d, bars = ImageDraw.Draw(sound), 60
    loud = np.array([np.sqrt(np.mean(b ** 2)) for b in np.array_split(pcm, bars)])
    for k, v in enumerate(loud / loud.max()):
        x, half = 30 + k * (size - 60) / bars, 4 + 210 * v
        d.rounded_rectangle((x, size / 2 - half, x + 5, size / 2 + half), 2, fill=RED)
    row([image, thing, sound], ["render image", "render sculpture", "render sound"]).save(
        here / "one-field.jpg", quality=90)


def pulse(view):
    """One second of each edition: the wave comes back on every kick."""
    size, seeds, films = 480, [1, 4, 7], []
    for s in seeds:
        film = render("examples/pulse.alea", s)[0]
        raw = subprocess.run(["ffmpeg", "-v", "error", "-ss", "2", "-i", str(film), "-frames:v", "30",
                              "-vf", f"scale={size}:{size}:flags=lanczos", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"],
                             check=True, capture_output=True).stdout
        films.append(np.frombuffer(raw, np.uint8).reshape(30, size, size, 3))
    gap = np.full((size, 12, 3), BLACK, np.uint8)
    webp([Image.fromarray(np.hstack([films[0][k], gap, films[1][k], gap, films[2][k]])) for k in range(30)],
         "pulse.webp", 33, 75)


def objects(view):
    vases = [view.load(render("examples/vase.alea", s)[0]) for s in (1, 2, 3, 4, 5, 6)]
    clay = ["#efebe2", "#ff4b2b", "#efebe2", "#2b2b31", "#efebe2", "#8fa2ff"]
    top = view.draw(1600, 480, [dict(url=u, by="height", x=(k - 2.5) * 0.98, scale=1.25, turn=20, colour=c)
                                for k, (u, c) in enumerate(zip(vases, clay))],
                    dict(elev=12, dist=4.3, look=0.6))
    items = []
    for s in (1, 2, 3):
        for f in render("examples/stones.alea", s):
            items.append((view.load(f), f))
    sizes = [view.page.evaluate("u => load(u)", u) for u, _ in items]
    total = sum(max(a[0], a[2]) for a in sizes) + 0.35 * (len(sizes) - 1)
    placed, x = [], -total / 2
    for (u, _), a in zip(items, sizes):
        w = max(a[0], a[2])
        placed.append(dict(url=u, x=x + w / 2, scale=a[1], by="height", turn=30))
        x += w + 0.35
    bottom = view.draw(1600, 330, placed, dict(elev=10, dist=total * 0.53, look=1.45))
    out = Image.new("RGB", (1600, 810), BLACK)
    out.paste(top, (0, 0))
    out.paste(bottom, (0, 480))
    out.save(here / "objects.jpg", quality=90)


def gallery(view):
    works = [("weave", 1), ("network", 3), ("riso", 3), ("dense-circuit", 3), ("mondria", 3)]
    tiles = []
    for name, seed in works:
        png = render(f"examples/{name}.alea", seed, still=True)[0]
        im = Image.open(png).convert("RGB")
        s = min(im.size)
        x, y = (im.width - s) // 2, (im.height - s) // 2
        tiles.append(im.crop((x, y, x + s, y + s)).resize((400, 400), Image.LANCZOS))
    row(tiles, [f"{name}.alea" for name, _ in works], gap=10).save(here / "gallery.jpg", quality=90)


ALL = dict(hero=hero, silk=silk, one_field=one_field, pulse=pulse, objects=objects, gallery=gallery)

if __name__ == "__main__":
    with Viewer() as view:
        for name in sys.argv[1:] or ALL:
            ALL[name](view)
            print(name)
