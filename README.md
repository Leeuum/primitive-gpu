# Primitive Pictures, on the GPU

Rebuild any picture from simple shapes (triangles, rectangles, circles, curves and more), one shape at a time.

A Rust port of Michael Fogleman's [primitive](https://github.com/fogleman/primitive) that scores candidate shapes on the graphics card with [wgpu](https://wgpu.rs): about 10 to 20 million tries per second on an RTX 2060 at the default working size, and one shape takes roughly 20,000 to 25,000 tries (`-v` prints the rate on your machine). It has two programs: the command-line `primitive-gpu`, with the original's flags plus a few new ones, and `primitive-gui`, a browser interface for pictures, videos and image sequences.

![The browser GUI building a video frame by frame with rotated rectangles](docs/images/gui.jpg)

## What's new compared to the original

**About 10 to 14 times faster than the original, with slightly better results.** The same photo, 1000 rotated rectangles at alpha 210, with the clocks in real time. The top row is the original Go program on a Ryzen 7 2700 (all 16 threads busy), and the bottom row is primitive-gpu on an RTX 2060 (one thread busy, so the rest of the computer stays free). The search picture is 256 pixels on the left and 1024 on the right ([full-quality MP4](https://github.com/Leeuum/primitive-gallery/blob/main/images/speed-taxi.mp4)):

<a href="https://github.com/Leeuum/primitive-gallery/blob/main/images/speed-taxi.mp4"><img src="https://raw.githubusercontent.com/Leeuum/primitive-gallery/main/images/speed-taxi.gif" width="100%" alt="Four copies of a red taxi building up from rectangles: the original program takes 16.37 s and 44.13 s, primitive-gpu takes 1.27 s and 3.07 s"></a>

- **Video.** Scoring on the graphics card makes a whole video practical, not just a single picture. Give the GUI a video or an image sequence and it rebuilds every frame. In "build on" mode each frame adds new shapes over the frame before, so the picture changes smoothly instead of flickering; in "fresh" mode every frame starts empty and the shapes jump around; in "reuse" mode each frame keeps the shapes of the frame before that still fit, and adds new ones.

  ![A video of a person in the woods, rebuilt from simple shapes](docs/images/video.gif)

- **Loops.** "Loop video" makes a clip whose last frame leads back into its first, so it repeats without a jump:

  ![A looping video of a person climbing a tree, rebuilt from rotated rectangles](docs/images/tree.gif)

- **Shape rules.** Steer the look instead of leaving it all to the search: make every shape lean one way or point at a spot, set the smallest and largest size, keep shapes long and thin or chunky, snap them to a grid, or paint an area on the picture where the shapes stay or where the small detail shapes go:

  ![A red taxi rebuilt nine times with different shape rules: one angle, angle steps, point at a spot, rings around a spot, snap to a grid, a mask around the taxi, a detail map, a high minimum length, and a minimum length that rises during the build](docs/images/rules-3x3.jpg)

- **Keyframes: change settings during a build.** A timeline under the picture counts the shapes, like the frames in an animation program. Click the dot beside a setting to set a keyframe at the playhead, and the build switches to that value when it reaches that shape. Number settings change smoothly between two keyframes. One picture can mix several looks: big, rough shapes for the base, then fine detail in just the area you paint. The painted area can have keyframes too. Drag the playhead back to see an earlier stage. Change or move a keyframe and only the shapes after it are built again. Restart plays the same keyframes again, so you set them up once and try as many seeds as you like. Still pictures only for now.

- **A browser GUI.** With `-lan` it works from any device on your network. Hover over a setting to see what it does. Snapshots keep up to 8 results to flick between (keys 1 to 8), and a build timer shows how long each result took, so settings are easy to compare. Export at any size up to 4K without searching again. Render straight to MP4, WebM (with the original sound), GIF or an image sequence. Save your work to a file and carry on later. PNG and SVG exports carry the settings and keyframes they were made with, so anyone can drop one onto the page and use the same recipe.

## Gallery

<p align="center">
  <img src="https://raw.githubusercontent.com/Leeuum/primitive-gallery/main/images/example1.jpg" width="41.16%" alt="An armored figure aiming a pistol">
  <img src="https://raw.githubusercontent.com/Leeuum/primitive-gallery/main/images/example2.jpg" width="17.38%" alt="A neon sign on a city street at night">
  <img src="https://raw.githubusercontent.com/Leeuum/primitive-gallery/main/images/example3.jpg" width="38.66%" alt="A person in red walking down a patterned hallway"><br>
  <img src="https://raw.githubusercontent.com/Leeuum/primitive-gallery/main/images/example7.gif" width="59.60%" alt="Orange rays of light, built up shape by shape">
  <img src="https://raw.githubusercontent.com/Leeuum/primitive-gallery/main/images/example8.jpg" width="38.10%" alt="A person surrounded by piles of objects"><br>
  <img src="https://raw.githubusercontent.com/Leeuum/primitive-gallery/main/images/example4.jpg" width="39.60%" alt="Two figures on a dark street">
  <img src="https://raw.githubusercontent.com/Leeuum/primitive-gallery/main/images/example11.jpg" width="16.79%" alt="A man in a checked shirt">
  <img src="https://raw.githubusercontent.com/Leeuum/primitive-gallery/main/images/example6.jpg" width="40.81%" alt="A person standing in a dark doorway"><br>
  <img src="https://raw.githubusercontent.com/Leeuum/primitive-gallery/main/images/example12.jpg" width="53.06%" alt="A man in a suit in front of colored lights">
  <img src="https://raw.githubusercontent.com/Leeuum/primitive-gallery/main/images/example9.jpg" width="44.64%" alt="The browser GUI rebuilding a scene from a video">
</p>

Some of these are stylized frames from films and TV shows, shown only to demonstrate the program. See the [gallery repository](https://github.com/Leeuum/primitive-gallery) for credits.

## Download

No install needed. Get the file for your computer from the [Releases page](https://github.com/Leeuum/primitive-gpu/releases/latest) (Windows, Mac with Apple Silicon, or Linux), unzip it, and double-click `primitive-gui`. The GUI opens in your browser. Close the small text window to stop it. Closing only the browser tab does not stop it, so your work is still there when you open the page again. ffmpeg comes included. The files ending in `no-ffmpeg` are much smaller and leave it out: they work for pictures, and use the ffmpeg on your system for videos, GIFs and HEIC photos. The download has only the GUI; to use the command-line program, build it yourself (see [Building](#building)).

The first time, Windows and Mac warn you because the program is not signed:

- **Windows:** click "More info", then "Run anyway".
- **Mac:** click "Done", then open System Settings > Privacy & Security and click "Open Anyway".

`START-HERE.txt` in the download explains the rest.

## How it works

The canvas starts as the average colour of the target. The program finds the shape that brings the canvas closest to the target, adds it, and repeats. To find each shape:

1. **Random phase.** Many random shapes are scored. The best few become starting points.
2. **Climb phase.** Each starting point is nudged again and again (move a corner, rotate), keeping each nudge that improves the score.
3. **Commit.** The best shape is drawn onto the canvas.

Each shape's colour is worked out directly from the pixels under it. The score is the root-mean-square difference from the target (lower is closer).

The GPU only *ranks* candidates; the winner is drawn again on the CPU with exact whole-number maths. Triangles, rectangles, ellipses, circles and rotated rectangles use the same whole-number maths on both sides, so the GPU picks the same winners as an exact CPU search. Curves, rotated ellipses and polygons have anti-aliased edges that differ slightly between the two, so the GPU picks a different winner in about 1% of batches. `rust/check.sh` tests both.

## Speed

Search time for 50 shapes at the default 256-pixel working size, without start-up and saving (Ryzen 7 2700, RTX 2060, `examples/monalisa.png`, mean of 3 seeds):

| Shape | combo | triangle | rect | ellipse | circle | rotated rect | curve | rotated ellipse | polygon |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Seconds | 0.24 | 0.15 | 0.09 | 0.12 | 0.11 | 0.11 | 0.22 | 0.25 | 0.24 |

Compared with the original Go program on the same machine (200 shapes of one kind on `examples/monalisa.png`, default settings, whole run including start-up and saving, all CPU cores for the original). Both reach about the same final score:

| Shape | Original | This port | Faster by |
| --- | ---: | ---: | ---: |
| triangle | 5.8 s | 0.64 s | 9x |
| rotated rect | 5.1 s | 0.61 s | 8x |
| curve | 7.1 s | 1.1 s | 6.5x |

Short runs like these are partly start-up time (about 0.3 s to open the graphics card). On longer runs the gap grows: see the taxi video above.

## Building

To build it yourself, you need [Rust](https://rustup.rs), a graphics card with Vulkan, Metal or DirectX 12, and [ffmpeg](https://ffmpeg.org) for videos and formats such as HEIC.

```bash
cd rust
cargo build --release
```

The programs land in `rust/target/release/`. They use an `ffmpeg` placed next to them first, then the one on the system path.

## Command-line use

The command-line program is not in the download. Build it as shown above.

```bash
cd rust
target/release/primitive-gpu -i ../examples/monalisa.png -o out.png -n 100 -m 1 -v
```

| Flag | Default | Description |
| --- | --- | --- |
| `i` | n/a | input image (`-` reads standard input) |
| `o` | n/a | output file: `.png`, `.jpg`, `.svg` or `.gif` (repeatable; `-` writes SVG to standard output) |
| `n` | n/a | number of shapes (repeatable; each uses the `-m`, `-a` and `-rep` before it) |
| `m` | 1 | mode: 0=combo, 1=triangle, 2=rect, 3=ellipse, 4=circle, 5=rotatedrect, 6=beziers, 7=rotatedellipse, 8=polygon |
| `a` | 128 | shape alpha (0 lets the search choose) |
| `bg` | average | starting background colour (hex) |
| `r` | 256 | working size for the search |
| `s` | 1024 | output image size |
| `j` | all cores | number of CPU threads |
| `nth` | 1 | save every Nth frame (with `%d` in the output path) |
| `rep` | 0 | extra shapes per step with a smaller search (good for curves) |
| `metric` | squared | `squared` or `plain` (flatter, bolder shapes) |
| `score` | off | stop once the score is at or below this, e.g. 0.03 |
| `v`, `vv` | off | verbose output (`-vv` adds a timing table) |

GPU search tuning:

| Flag | Default | Description |
| --- | --- | --- |
| `chains` | 16 | hill-climbing chains per shape |
| `random` | 1000 | random tries that seed each chain |
| `age` | 100 | tries without improvement before a chain stops |
| `k` | 64 | nudges each chain tries per GPU round |
| `seed` | clock | random seed; the same seed and the same `-j` give the same picture |
| `raster` | gpu | who draws the candidate shapes: `gpu` or `cpu` (the older path) |
| `search` | gpu | where the search runs: `gpu` also makes and picks the candidates on the GPU (every shape mode), `cpu` makes them on the CPU; the same seed gives a different picture on each |
| `check` | off | also score every candidate exactly on the CPU and report the GPU's error (slow) |

Creative rules for the shapes (all off by default):

| Flag | Default | Description |
| --- | --- | --- |
| `angle` | off | every shape leans this way, in degrees: 0 = flat, 90 = upright (angle rules work with modes 5, 6 and 7) |
| `angle-step` | off | only angles this many degrees apart, e.g. 45; counted from `-angle` |
| `toward` | off | shapes point at a spot: `x,y` in percent of the width and height, e.g. `50,30` |
| `around` | off | shapes run in rings around a spot (`x,y` in percent) |
| `min-size` | off | smallest shape, in percent of the picture's long side |
| `max-size` | off | largest shape, in percent of the picture's long side |
| `shrink` | off | the largest size falls from `-max-size` to `-min-size` during the run (big shapes first, details last) |
| `min-ratio` | off | shapes are at least this many times as long as wide (thin strokes); modes 2, 3, 5 and 7 only |
| `max-ratio` | off | shapes are at most this many times as long as wide (1 = square); modes 2, 3, 5 and 7 only |
| `grid` | off | snap shapes to a grid of this many cells along the long side |
| `mask` | off | picture of the area where shapes may be: white = allowed |
| `detail` | off | picture of the detail area: white = small shapes (up to `-min-size`), black = big shapes (half of `-max-size` up to it) |

For example, `-m 5 -toward 75,20` makes every rectangle point at a spot in the upper right, and `-m 2 -grid 16` gives a mosaic of tiles.

GIF output animates the shapes being added. With `%d` in a PNG, JPG or SVG name, every frame is saved as its own file.

## Browser GUI

```bash
cd rust
target/release/primitive-gui            # opens http://localhost:8640 in the browser
target/release/primitive-gui -port 9000 -j 8 -no-open
target/release/primitive-gui -lan        # also lets your phone or laptop open the page
```

By default only this computer can open the page. With `-lan`, any device on the same network can use it, and the program prints the address to open there.

- **Input:** an image, a video, or a folder of pictures (an image sequence). "Open…" browses the home folder of the computer the program runs on, or uploads files from the device you use.
- **Camera:** use the camera of the device the page is open on as a live picture. Browsers allow this only on `http://localhost` (the computer that runs the program, or another device through an SSH tunnel) or on an https address, so not on the plain address that `-lan` prints. On a phone, a button switches between the front and back camera.
- **Phone:** with `-lan`, small touch screens get their own layout. Drag left or right on the picture to change a setting, and up or down to pick another one. Zoom with two fingers, and use undo and redo to step through your changes. A strip of small previews shows your picture in each kind of shape. Keyframes can only be made on the computer page.
- **Snapshots:** look at a slot without changing your work, or right-click it to use its settings again.
- **Stopping:** stop each picture at a number of shapes, at a match percentage, or at a score. "Fewest shapes" sets a minimum first.
- **Shape rules:** the command-line rules (direction, size, proportions, grid), plus an area you paint on the picture. Shapes either stay inside it, or the small shapes go there and the rest gets big shapes. "Load mask" uses a black and white video or a folder of pictures instead, so the area can follow something that moves.
- **Keyframes (still pictures):** click the dot beside a setting or the painted area to set a keyframe at the playhead. Yellow: keyframe on this shape. Green: keyframes elsewhere. Orange: changed but not keyed. Number settings change smoothly between keyframes. Right-click a setting for more options.
- **Export:** PNG, JPG, SVG or a timelapse, at any size up to 4K, without a new search.
- **Save files:** a `.primitive` file keeps the settings, keyframes, painted areas and shapes so far, so you can carry on later. It can include the original picture; videos build again from the start. It stores a folder path, so keep it for your own use.
- **Where files go:** Save, Export and Render each ask for a folder the first time and can remember it. "Download to this device" sends the file to the browser instead, which is handy from a phone.
- **Recipes:** PNG and SVG exports carry their settings, keyframes and painted areas (no file names). Drop one onto the page to reuse it. Websites and chat apps often strip this data, so send the file itself (for example in a zip).
- **Videos:** each frame starts fresh, builds on the one before, or reuses its shapes. "Loop video" makes the last frame lead back into the first. "Save pictures in the background" makes the "build on" and "reuse" modes faster.
- **Render:** MP4 or WebM (with the original sound), GIF, or an image sequence. Existing renders are never overwritten.

**Security:** the GUI has no password. By default it listens on this computer only. With `-lan` it listens on all network interfaces, so anyone on your network can use it and see your pictures: use `-lan` only on a network you trust, and never expose its port to the internet. To report a security problem, see [SECURITY.md](SECURITY.md).

## Testing and adding shapes

```bash
cd rust
./check.sh                  # GPU vs exact CPU scores for every mode: PASS or FAIL
./bench.sh > results.tsv    # speed: one row per mode, seed and picture
```

To add a shape, add a variant to the `Shape` enum in `rust/src/shapes.rs`, handle it in each of its methods, add a matching `walk_*` function to `rust/src/raster_score.wgsl`, and run `./check.sh`.

## Credits

- **Michael Fogleman** created the original [primitive](https://github.com/fogleman/primitive) algorithm and Go program (MIT licence). This port follows its design, flags and shape modes.
- **Rcidshacker**'s CUDA port, [primitive-gpu](https://github.com/Rcidshacker/primitive-gpu) (MIT licence), showed that the whole shape search can run on the graphics card without a trip back to the CPU between rounds. This port's GPU search (`search.wgsl`) is built on that idea, with its own code.
- The pictures in the `examples` folder are public domain or CC0. See [examples/CREDITS.md](examples/CREDITS.md).
- The film and TV frames in the gallery belong to their owners. See the [gallery repository](https://github.com/Leeuum/primitive-gallery).
- Written with **Claude**, using [Claude Code](https://claude.com/claude-code).

## Licence

MIT. See [LICENSE](LICENSE). The licence does not cover the pictures in the gallery.
