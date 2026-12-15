# WaveSculpt

[![CI](https://github.com/glad2os/wavesculpt/actions/workflows/ci.yml/badge.svg)](https://github.com/glad2os/wavesculpt/actions/workflows/ci.yml)

A multiband LFO shaper for VST3 and CLAP hosts. Draw tempo-synced curves and they drive volume, time, filter, drive, bit-crush, pan and stereo width across up to three bands. The editor is a phosphor LCD with a scope of the whole chain's output. The plugin is written in Rust on [nice-plug](https://codeberg.org/RustAudio/nice-plug).

![WaveSculpt editor with the Low band curve and the scope](docs/preview.png)

**[Download the latest release](https://github.com/glad2os/wavesculpt/releases/latest)** · **[Architecture and DSP notes in Russian](docs/ARCHITECTURE.ru.md)** · **[CI builds](https://github.com/glad2os/wavesculpt/actions/workflows/ci.yml)**

## Install

Releases ship VST3 and CLAP for Apple Silicon Macs running macOS 11 or later.

1. Unzip the download. Copy `wavesculpt.vst3` to `~/Library/Audio/Plug-Ins/VST3/` and `wavesculpt.clap` to `~/Library/Audio/Plug-Ins/CLAP/`.
2. Restart your DAW and rescan plug-ins. WaveSculpt is an audio effect; put it on an audio track or bus.

The builds are ad-hoc signed and not notarized, so macOS may block the downloaded plug-in. To allow it, remove the quarantine flag or [build from source](#build):

```bash
xattr -dr com.apple.quarantine ~/Library/Audio/Plug-Ins/VST3/wavesculpt.vst3 ~/Library/Audio/Plug-Ins/CLAP/wavesculpt.clap
```

## What it does

- **Three bands.** An LR4 crossover (ZDF SVF, phase-compensated) splits the signal into Low, Mid and High. Each band has its own volume curve, depth, mix and bypass. A Full band mode is also available.
- **Seven shapers on one LFO clock:**
  - **Time:** a dual-playhead stutter with Hermite interpolation.
  - **Filter:** LP, HP, BP or notch at 12 or 24 dB.
  - **Drive:** four curves with half-band oversampling.
  - **Crush.**
  - **Pan:** equal-power or Haas.
  - **Width:** M/S, with an optional mono Low band.
- **A reorderable rack.** Click a module in the chain row and move it with `<` `>`. The new order crossfades in over 5 + 5 ms. The audio thread does not allocate or lock.
- **Triggers.** The LFO can follow the host transport, restart on a MIDI note (sample-accurate) or restart on an audio transient from the main input or the sidechain. It can run in one-shot mode. The envelope follower can modulate depth and rate.
- **Curve editor.** Uses quadratic Bézier segments:
  - drag a node or handle to move it;
  - double-click empty space to add a node;
  - right-click a node to delete it, or a handle to straighten its segment.

## Use the editor

- **Knobs.** Drag up or down. Hold Shift for fine steps, double-click to reset, or use the mouse wheel for 1 % steps.
- **Switches.** Click to go to the next value, right-click to go to the previous one.
- **Pages.** Pages `01`, `02` and `03` show the selected module, the global controls and the trigger settings.
- **Typing values.** Click the value under a knob and type a number:
  - Enter applies, Esc cancels;
  - Tab and Shift+Tab move to the next or previous control and continue onto the next page;
  - the bottom line shows the parameter's range.

  The input accepts `2.5k` or `2.5 kHz`, `200 Hz`, `-6 dB`, `50` or `50 %` and `12,5 ms`, and on switches a value name such as `notch` or `on`. Some hosts keep keyboard input for themselves; in Live, enable keyboard input for plug-in windows.
- **Zoom.** The `100%` button in the bottom-right corner opens a 75 / 100 / 125 / 150 % menu. The zoom level is saved with the project. Resizing goes through the host, which may refuse it.

## Build

You need Rust stable (1.88 or later) and, on macOS, the Command Line Tools.

```bash
cargo xtask bundle wavesculpt --release
```

This writes `target/bundled/wavesculpt.vst3` and `target/bundled/wavesculpt.clap`. On macOS, copy them to `~/Library/Audio/Plug-Ins/VST3` and `~/Library/Audio/Plug-Ins/CLAP`, then rescan in your DAW. Local builds are ad-hoc signed and not notarized.

## Tests

```bash
cargo test --release
cargo test -p wavesculpt --lib render_preview -- --ignored   # renders the editor to target/preview-*.ppm
```

The tests cover:
- the crossover sum;
- the Bézier solver;
- each shaper;
- click-free rack reordering;
- the scope matching the real output;
- MIDI and transient retrigger;
- the editor layout.

Debug builds abort if `process()` allocates (`assert_process_allocs`).

CI also runs [pluginval](https://github.com/Tracktion/pluginval) at strictness 10 on the VST3 and [clap-validator](https://github.com/free-audio/clap-validator) on the CLAP bundle, with no tests excluded.

## Source and credits

Built on [nice-plug](https://codeberg.org/RustAudio/nice-plug) (ISC), the maintained fork of nih-plug, and its egui adapter.

The palette, the 6×11 bitmap glyphs (`src/gui/font.rs`) and the chanterelle illustration (`src/gui/plate.raw`) come from [glad2os/comfyui-phosphor-lcd](https://github.com/glad2os/comfyui-phosphor-lcd), released under GPL-3.0. The editor layout follows [Phosphor Kick](https://github.com/glad2os/phosphor-kick).

WaveSculpt is licensed under GPL-3.0-or-later, see [LICENSE](LICENSE).
