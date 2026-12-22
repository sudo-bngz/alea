<p align="center"><img src="docs/images/hero.webp" alt="alea: code that paints. A sea of small islands, each one another edition of the same program" width="100%"></p>

<h3 align="center">Write a work once. Get a different one every time you run it.</h3>

<p align="center">
  <a href="https://alea.bngz.io/playground.html"><b>Try it in the browser</b></a> ·
  <a href="https://alea.bngz.io/handbook.html">Handbook</a> ·
  <a href="https://alea.bngz.io">Website</a> ·
  <a href="#install">Install</a>
</p>

<p align="center">
  <a href="https://github.com/sudo-bngz/alea/actions/workflows/ci.yml"><img src="https://github.com/sudo-bngz/alea/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/sudo-bngz/alea/releases/latest"><img src="https://img.shields.io/github/v/release/sudo-bngz/alea" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT licence"></a>
</p>

alea is a small language for art made with chance. Put a `~` where you would
have chosen a number, and alea chooses it, differently at each run. The same
few lines give images, films, music, objects to print and worlds for a game.

```sh
brew install sudo-bngz/tap/alea
alea silk.alea -n 20               # the program below: twenty pictures no one has seen
```

## Ten lines, endless silk

```alea
work Silk {
  let cloth = warp(clouds(scale: ~between(1, 2.2), detail: 2),
                   amount: ~between(0.1, 0.35), scale: 2)
  let folds = 0.5 + 0.5 * sin(cloth * ~between(4, 12) * tau)

  render image(film(folds, 0.05), palette: choose {
      ["#0a0a0c", "#ff4b2b", "#ffd9c2"]     // red
    | ["#0a0a0c", "#2b4bff", "#dfe6ff"]     // blue
    | ["#101014", "#c9ff3d", "#f6f7eb"]     // acid
  })
}
```

<p align="center"><img src="docs/images/silk.jpg" alt="Four editions of Silk: folds of red, acid green and blue cloth, each with its seed" width="100%"></p>

`~between(4, 12)` draws the number of folds. `choose` picks the dye. Every
edition is named by its **seed**, and a seed gives back the same picture, byte
for byte, on any machine: `alea silk.alea --seed 5` is the green one, always.

## One idea, three forms

> **A field is the stream of creation. A render is its expression. Chance is how it becomes real.**

```alea
work OneField {
  field idea = sin(warp(clouds(scale: 1.6, detail: 2), amount: 0.2) * ~between(3, 5) * tau)

  render image(idea, palette: ["#0a0a0c", "#ff4b2b", "#ffd9c2"])          // to look at
  render sculpture(idea, format: "glb", mode: "surface", side: 80, relief: 0.14,
                   palette: ["#1c1c21", "#ff4b2b", "#ffd9c2"])            // to hold
  render sound(idea, duration: 8)                                         // to hear
}
```

<p align="center"><img src="docs/images/one-field.jpg" alt="The same field as a picture, as a surface in 3D and as the loudness of a sound" width="100%"></p>

In alea everything is a field: a number at every point, before it is anything.
A render gives it a form. The idea is the same three times; only its
expression changes.

## A world per seed

The islands at the top of this page are one program, and here is all of it:

```alea
work Island {
  let rough  = ~between(0.12, 0.3)
  let relief = clouds(scale: ~between(2.5, 4)) * (1 - rough)
             + clouds(scale: ~between(8, 12)) * rough

  // high in the middle, under water at the edges; the sea is flat
  let shore = smoothstep(0.5, 0.15, distance(x, y, 0.5, 0.5))
  let land  = max(relief * shore * 1.5 - 0.22, 0)

  let climate = choose {
      [[0, "#0f4c75"], [0.02, "#e8d5a3"], [0.09, "#6a994e"],
       [0.45, "#386641"], [0.7, "#7f7568"], [0.88, "#ffffff"]]   // temperate
    | [[0, "#0b7a75"], [0.02, "#ffe8c2"], [0.12, "#f2a65a"],
       [0.5, "#d1495b"], [1, "#5b2333"]]   // desert
    | [[0, "#17263f"], [0.02, "#5f93b5"], [0.12, "#2f5f86"],
       [0.35, "#7fb2cf"], [0.6, "#e6f3fa"]]   // arctic
    | [[0, "#14141a"], [0.02, "#2a2a30"], [0.4, "#3b3336"],
       [0.72, "#7a1f12"], [0.86, "#ff4b2b"], [1, "#ffd08a"]]   // volcanic
  }

  render sculpture(land, format: "glb", unit: "m", side: 100, base: 6,
                   relief: ~between(0.22, 0.34), resolution: 256, palette: climate)
}
```

`format: "glb"` opens in Blender, Godot, Unity or a web page, with its colours.
Leave it out and you get an STL for a 3D printer: vases, lithophanes of your
photos, stones and columns.

<p align="center"><img src="docs/images/objects.jpg" alt="Six vases from vase.alea, and boulders, columns, urns and standing stones from stones.alea" width="100%"></p>
<p align="center"><sub><a href="examples/vase.alea">vase.alea</a>, six editions (coloured here, to tell them apart) · <a href="examples/stones.alea">stones.alea</a>, three editions of four objects</sub></p>

## It moves, on its own beat

```alea
work Pulse {
  let form = warp(blob(0.5, 0.5, size: ~between(0.5, 0.7), softness: 0.35), amount: 0.1)
  let wave = 0.5 + 0.5 * sin((distance(x, y, 0.5, 0.5) * ~between(2, 4) - t * 8) * tau)
  let ink  = dots(count: 40, size: 0.08 + 1.15 * form * wave)

  let bars  = meter(120, bars: 4)                      // 8 seconds
  let kick  = steps("X...X...", bars: bars, y: 0.1)
  let ticks = euclid(choose { 5 | 7 | 11 }, 16, bars: bars, y: 0.8)

  render video(ink, duration: bars.length,
               palette: ["#0a0a0c", choose { "#ff4b2b" | "#c9ff3d" | "#8fa2ff" }],
               sound: [notes(kick, "drum"), notes(ticks, "drum", gain: 0.5)])
}
```

<p align="center"><img src="docs/images/pulse.webp" alt="Three editions of Pulse: halftone rings leaving the centre, in red, acid green and blue" width="100%"></p>

`t` is time, and `sound:` is the music. The wave leaves the centre on every
kick, because both come from the same program. alea has drums, basses, pads,
chords and arpeggios, and `synth { … }` builds your own.

## What you can make

| `render …` | You get |
|---|---|
| `image` | a PNG of any size, in a named palette or your own colours |
| `video` | an MP4 with its sound (needs [ffmpeg](https://ffmpeg.org)) |
| `sound` | a WAV: drones, notes, textures, rhythms, a voice reading a text |
| `sculpture` | an STL to print or a GLB for a game or a scene: reliefs, discs, cylinders, spheres, lithophanes |
| `midi` | a MIDI file, or MIDI played live into your DAW, in time with its clock |
| `--web page.html` | one self-contained page that draws a new edition at every visit |

<p align="center"><img src="docs/images/gallery.jpg" alt="One edition each of five examples: weave, network, riso, dense-circuit and mondria" width="100%"></p>

And some of what goes in:

- **Your files.** `open("tune.mid")` reads a photo, a sound, a text or a MIDI
  file; `choose(files("poems/*.txt"))` gives each edition its own.
- **An image model.** `imagine("a lighthouse in fog")` asks the engine you
  choose for a picture, keeps it, and lets the work cut it, warp it or print
  it in three inks.
- **Memory.** A `grow` block computes each generation of a field from the
  last: reaction–diffusion, sand piles, cellular life.
- **Scenes.** `timeline([scene(rings, 5), glitch(0.6), scene(sky, 6)])` puts
  works one after another, with fades, wipes, morphs and glitches.
- **Pipes.** `cat photo.png | alea riso.alea > print.png` prints a photo in
  three inks, with a new misregistration every time.

## In your studio

The [plugin](plugin/) (VST3 and CLAP) plays a work's music in time with
Ableton Live, Bitwig or Reaper: a new edition every few bars, each layer to
its own instrument.

<p align="center"><img src="plugin/window.png" alt="The alea plugin: edition and macro knobs, the work's picture and its notes" width="80%"></p>

A synth written in alea also compiles to a patch for the M-VAVE FM-1:
`alea bass.alea -n 8 --fm1 bass.syx` is eight basses in one bank, for the
[ALEA engine](fm1/) of a fork of the Felucca firmware
([sudo-bngz/Felucca](https://github.com/sudo-bngz/Felucca)), sent from
[alea.bngz.io/fm1.html](https://alea.bngz.io/fm1.html).

## Install

**Nothing to install:** the [playground](https://alea.bngz.io/playground.html) runs alea in the browser, with examples and the tour.

**macOS and Linux:**

```sh
brew install sudo-bngz/tap/alea
```

**Any system:** download alea for macOS, Linux (x86_64, arm64) or Windows,
and the plugin, from the [latest release](https://github.com/sudo-bngz/alea/releases/latest).
On macOS, the first time: `xattr -d com.apple.quarantine alea`.

**With Rust:** `cargo install alea-lang` (the command is `alea`; add
`--features midi` for live MIDI, after `libasound2-dev` on Linux).

**Editor:** syntax highlighting for VS Code and compatible editors in
[editors/vscode](editors/vscode/).

## Learn

| | |
|---|---|
| **[The guide](docs/guide.md)** | the language, one idea per chapter |
| **[The tour](examples/tour/)** | twenty-nine small works that go with the guide, from `01-hello` to `29-timeline` |
| **[The handbook](https://alea.bngz.io/handbook.html)** | the guide and the reference as one illustrated page |
| **[The reference](docs/reference.md)** | every statement, function, render option and limit |
| **[The instruments](examples/instruments/)** | alea's instruments written as synths, to open, change and `use` |
| **[The examples](examples/)** | finished works to run and take apart: `silk`, `island`, `pulse`, `weave`, `vase`, `track`, `soundsystem`… |

## The language in one screen

```alea
use "lib/flower.alea"                      // other works, used as shapes

work Garden(petals = choose { 5 | 8 }) {   // parameters, for when another work calls this one
  let size  = ~between(0.1, 0.3)           // ~ draws from a distribution, once
  let grain = ~~uniform(0, 1) * 0.1        // ~~ draws at every point
  let shape = choose { 2: circle() | 1: blob() }   // a structural choice
  let ring  = kaleidoscope(shape, sides: petals)   // primitives: shapes, textures, transforms

  let star(cx, cy) = circle(cx, cy, ~between(0.01, 0.03))   // your own functions
  let crown = [star(0.5 + 0.4 * cos(k), 0.5 + 0.4 * sin(k)) for k in range(12)]   // lists, built by loops
  pattern stars = repeat ~poisson(80) event(size: ~between(0.002, 0.006))
  constraint count(stars) > 60             // every edition must satisfy this

  grow over 128 for 300 {                  // fields with a memory: each generation from the last
    cells = ~~uniform(0, 1) < 0.3
      then neighbours(cells) == 3 or (cells and neighbours(cells) == 2)
  }

  output merge(ring, merge(crown), stars) + grain   // what callers receive
  render image(output, palette: ["#0b1d3a", "#e94f37", "#f6f7eb"], bands: 6)   // palettes: a name or a list
  render image(mosaic([paint(output, palette: "night"), paint(merge(crown), palette: "ember")]))   // paintings, side by side
  render video(rotate(output, angle: t * 360), duration: 8)   // t is time
  render video(bloom(paint(at(output, ease(t, "out")))), duration: 8)   // time eased, filters on the pixels
}
```

Works read what they are given and write to the pipe, so they chain:

```sh
cat photo.png | alea riso.alea > print.png                  # input(), photo.luma, colours(photo, 3)
ffmpeg -i song.mp3 -f wav - | alea tour/24-listening.alea -o .   # song.bass, song.pulse, sound: [song]
cat a.png | alea soften.alea | alea poster.alea > print.png
alea tour/26-harmony.alea --midi --loop                      # live MIDI, a new edition each time (--features midi)
```

and make music in bars:

```alea
let m    = meter(100, bars: 8)
let prog = chords("functional", key: "D3", scale: "dorian", bars: m)   // a new progression each edition
render midi([drone(sky, harmony: prog), arp(prog, euclid(7, 16, bars: m), mode: "updown")], duration: m.length)
```

## Build from source

```sh
git clone https://github.com/sudo-bngz/alea && cd alea
cargo build --release
./target/release/alea examples/tour/01-hello.alea
```

Live MIDI needs `cargo build --release --features midi` (and on Linux,
`libasound2-dev` first). The plugin: `./plugin/build-macos.sh` on macOS, or
see [plugin/README.md](plugin/README.md). How the engine works, how it stays
fast, and how to build the browser version: [docs/architecture.md](docs/architecture.md).

## Licence

alea is under the [MIT licence](LICENSE). The plugin (`plugin/`) is under the
[GPL-3.0](plugin/LICENSE), as the VST3 bindings it builds on require. The
fonts have their own licences ([fonts/LICENSES.md](fonts/LICENSES.md)).
