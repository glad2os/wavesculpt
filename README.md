# WaveSculpt

[![CI](https://github.com/glad2os/wavesculpt/actions/workflows/ci.yml/badge.svg)](https://github.com/glad2os/wavesculpt/actions/workflows/ci.yml)

A multiband LFO shaper for VST3 and CLAP hosts. Draw tempo-synced curves and they drive volume, time, filter, drive, bit-crush, pan and stereo width across up to three bands. The editor is a phosphor LCD with a scope of the whole chain's output. The plugin is written in Rust on [nice-plug](https://codeberg.org/RustAudio/nice-plug).

![WaveSculpt editor with the Low band curve and the scope](docs/preview.png)

**[Download the latest release](https://github.com/glad2os/wavesculpt/releases/latest)** · **[Architecture and DSP notes in Russian](docs/ARCHITECTURE.ru.md)** · **[CI builds](https://github.com/glad2os/wavesculpt/actions/workflows/ci.yml)**

English below · **[Руководство на русском](#руководство-на-русском)**

## Install

Releases ship VST3 and CLAP for Apple Silicon Macs running macOS 11 or later.

1. Unzip the download. Copy `wavesculpt.vst3` to `~/Library/Audio/Plug-Ins/VST3/` and `wavesculpt.clap` to `~/Library/Audio/Plug-Ins/CLAP/`.
2. Restart your DAW and rescan plug-ins. WaveSculpt is an audio effect; put it on an audio track or bus.

The builds are ad-hoc signed and not notarized, so macOS may block the downloaded plug-in. To allow it, remove the quarantine flag or [build from source](#build):

```bash
xattr -dr com.apple.quarantine ~/Library/Audio/Plug-Ins/VST3/wavesculpt.vst3 ~/Library/Audio/Plug-Ins/CLAP/wavesculpt.clap
```

## What it's for

WaveSculpt moves a sound in time with the track. You draw one cycle of a curve, it repeats at the song tempo, and the curve drives an effect: how loud each band is, where the filter sits, how hard the signal is driven, where it sits in the stereo field. Typical uses:

- **Sidechain-style ducking without a sidechain.** A volume curve that dips on every beat pumps a pad or bass under the kick. With Audio Trigger it follows the real kick instead of the grid.
- **Ducking only part of the spectrum.** In 3-band mode, duck the Low band of a bass under the kick and leave its Mid and High alone.
- **Rhythmic movement.** Filter sweeps, gated chops, tremolo, auto-pan, stereo widening on the off-beat, drive or bit-crush that comes in on one step of the bar.
- **Stutter and tape effects.** The Time module jumps back in time, freezes or reverses on the curve's shape.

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
  - double-click empty space to add a node (up to 64 per curve);
  - right-click a node to delete it, or a handle to straighten its segment.
- **Latency.** The plugin reports no latency to the host. Drive's 2x and 4x oversampling delays the signal by about 3–5 samples and Time by 2 samples (under 0.1 ms at 48 kHz); the delay varies slightly with frequency, so it isn't compensated.

## How it works

1. **One LFO clock.** All curves share one phase. By default it follows the host grid; it can also restart on a MIDI note or an audio hit. **RATE** sets how long one cycle is.
2. **Nine curves.** Each curve goes from 0 (bottom) to 1 (top) across one cycle:
   - **LOW, MID, HIGH** set the volume of each band;
   - **TIME, FILT, DRIVE, CRUSH, PAN, WIDTH** control the module of the same name.
3. **A chain of modules.** The signal goes `IN → TIME → DRIVE → CRUSH → FILTER → PAN → VOL+WID → OUT` by default; you can reorder it. **VOL+WID** splits the signal into bands, applies the band volume curves and the width, and sums the bands back.
4. **Effect modules start switched off.** Only the band volume curves act on a fresh instance. Turn a module on with its switch on page `01`.

## Controls

The editor has four rows: the header, the curve editor and scope, the module chain, and three pages of knobs. The bottom line shows hints and the zoom button.

### Editor basics

- **Knobs.** Drag up or down. Hold Shift for fine steps, double-click to reset, or use the mouse wheel for 1 % steps.
- **Switches.** Click to go to the next value, right-click to go to the previous one.
- **Typing values.** Click the value under a knob and type a number:
  - Enter applies, Esc cancels;
  - Tab and Shift+Tab move to the next or previous control and continue onto the next page;
  - the bottom line shows the parameter's range.

  The input accepts `2.5k` or `2.5 kHz`, `200 Hz`, `-6 dB`, `50` or `50 %` and `12,5 ms`, and on switches a value name such as `notch` or `on`. Some hosts keep keyboard input for themselves; in Live, enable keyboard input for plug-in windows.
- **Zoom.** The `100%` button in the bottom-right corner opens a 75 / 100 / 125 / 150 % menu. The zoom level is saved with the project. Resizing goes through the host, which may refuse it.

### Header

| Control | What it does |
|---|---|
| **`<` RATE `>`** | Length of one LFO cycle: 1/16, 1/8, 1/4 (default), 1/2, 1 bar, 2 bars or 4 bars. The arrows step through the list; clicking the button does the same. |
| **3 BANDS / FULL BAND** | **3 BANDS** splits the signal into Low, Mid and High, each with its own volume curve. **FULL BAND** skips the crossover: the LOW tab becomes **VOL**, and its curve shapes the volume of the whole signal. |
| **Status** (right) | Display only. **> PLAY**: the host is playing and the LFO is locked to its grid. **FREE RUN**: the transport is stopped and the LFO keeps running at the host tempo. **`* TRIG *`** flashes on each trigger. |
| **LFO SHAPER / … BPM** | The host tempo the LFO follows. |

### Envelope panel (left)

| Control | What it does |
|---|---|
| **ENV** meter and number | Level of the envelope follower, 0 to 1, after the trigger page's **GAIN**. It drives **E>DEPTH** and **E>RATE**. |
| **TRIG** | Display only: flashes on each MIDI or audio trigger. |
| **SYNC …** | Display only: the current LFO sync mode (HOST, MIDI or AUDIO). |

### Curve editor and scope

| Control | What it does |
|---|---|
| **Curve tabs** | **LOW, MID, HIGH, TIME, FILT, DRIVE, CRUSH, PAN, WIDTH.** In Full band mode LOW is shown as **VOL**. Click a tab to edit that curve and open its page `01`. The filled tab is selected. A bright label means the curve is active; a dim one means its module is off, its band is bypassed, or the band is unused in Full band mode. |
| **Graph** | X is the position in the cycle, Y is the curve value from 0 to 1. The selected curve is a solid line; the others are dotted. Behind it, the scope shows the input as dots and the output as a filled outline, so you can see what the curves do to the sound. The vertical dashed line with a marker is the playhead. |
| **Editing the curve** | Drag a node or a handle to move it. Double-click empty space to add a node, up to 64 per curve. Right-click a node to delete it, or a handle to straighten its segment. The first and last nodes move together vertically so the cycle loops without a jump. |
| **PHASE / X Y** (top right) | The playhead position in the cycle. While you point at or drag a node, it shows the node's X and Y. |

What 0 and 1 mean for each curve:

| Curve | Bottom (0) | Top (1) |
|---|---|---|
| LOW, MID, HIGH | the band is turned down by its **DEPTH** | full volume |
| TIME | furthest back in time, by **RANGE** | live sound |
| FILT | cutoff at **MIN** | cutoff at **MAX** |
| DRIVE | drive at **MIN** | drive at **MAX** |
| CRUSH | clean | full **BITS** and **RATE** |
| PAN | left (0.5 is centre) | right |
| WIDTH | mono (0.5 is unchanged) | twice as wide |

On the TIME curve, the slope matters as well as the height: a flat line plays normally, a falling line slows the sound down to a stop or plays it backwards, and a vertical step jumps the playback head, which gives a stutter.

### Module chain

| Control | What it does |
|---|---|
| **IN > … > OUT** | The order the signal passes through the modules. Click a module to select its curve and page. A dim module is switched off. |
| **`<` `>`** | Move the selected module one slot earlier or later. The change crossfades in over about 10 ms, so it doesn't click. |
| **RESET** | Back to the default order: TIME, DRIVE, CRUSH, FILTER, PAN, VOL+WID. |

### Page 01: the selected curve

The first page changes with the selected curve.

**LOW, MID, HIGH (band volume)**

| Control | Range, default | What it does |
|---|---|---|
| **DEPTH** | 0–100 %, 100 % | How far the curve can turn the band down. At 100 % the bottom of the curve is silence; at 50 % it's half volume; at 0 % the curve does nothing. |
| **BAND MIX** | 0–100 %, 100 % | Dry/wet for this band only. |
| **BYPASS** | Off / On | Passes the band through unshaped. |

**TIME (stutter, freeze, reverse)**

| Control | Range, default | What it does |
|---|---|---|
| **TIME** | Off / On | Turns the module on. |
| **RANGE** | 0–1 cycle, 0.5 | How far back in time the bottom of the curve reaches, as a fraction of the LFO cycle. |
| **MIX** | 0–100 %, 100 % | Dry/wet. |
| **X-FADE** | 2–5 ms, 3 ms | Crossfade when the playback head jumps. Longer is smoother, shorter is punchier. |

**FILTER**

| Control | Range, default | What it does |
|---|---|---|
| **FILTER** | Off / On | Turns the module on. |
| **TYPE** | Low-pass, High-pass, Band-pass, Notch | Filter type. |
| **SLOPE** | 12 dB, 24 dB | Steepness per octave. |
| **MIN** | 20 Hz–20 kHz, 200 Hz | Cutoff at the bottom of the curve. |
| **MAX** | 20 Hz–20 kHz, 12 kHz | Cutoff at the top of the curve. The sweep between MIN and MAX is even in octaves. |
| **RESO** | 0–100 %, 20 % | Resonance: a peak at the cutoff. |
| **MIX** | 0–100 %, 100 % | Dry/wet. |

**DRIVE (saturation)**

| Control | Range, default | What it does |
|---|---|---|
| **DRIVE** | Off / On | Turns the module on. |
| **TYPE** | Soft Clip, Hard Clip, Tube, Sine Fold | Character: smooth, hard-edged, asymmetric and warm, or folding back into bright harmonics. |
| **OVERSMPL** | Off, 2x, 4x; 2x | Oversampling. Higher values reduce harsh aliasing and cost more CPU. |
| **MIN** | 0–48 dB, 0 dB | Drive at the bottom of the curve. |
| **MAX** | 0–48 dB, 18 dB | Drive at the top of the curve. |
| **MIX** | 0–100 %, 100 % | Dry/wet. |

**CRUSH (bit and sample-rate reduction)**

| Control | Range, default | What it does |
|---|---|---|
| **CRUSH** | Off / On | Turns the module on. |
| **BITS** | 1–24 bit, 8 bit | Bit depth at the top of the curve. Fewer bits are noisier and grittier. The bottom of the curve is always clean. |
| **RATE** | 50 Hz–48 kHz, 8 kHz | Sample rate at the top of the curve. Lower is more lo-fi and metallic. |
| **LINEAR** | Off / On | Joins the held samples with straight lines instead of steps: a softer, less buzzy sound. |
| **MIX** | 0–100 %, 100 % | Dry/wet. |

**PAN**

| Control | Range, default | What it does |
|---|---|---|
| **PAN** | Off / On | Turns the module on. |
| **MODE** | Equal Power, Haas | **Equal Power** moves the stereo image with a constant-loudness law. **Haas** moves it by delaying one side slightly, which sounds wider and more natural on headphones. |
| **DEPTH** | 0–100 %, 100 % | How far the curve can push the sound to the side. |
| **HAAS** | 0–20 ms, 10 ms | In Haas mode, the delay at the curve's extremes. |

**WIDTH (stereo width)**

| Control | Range, default | What it does |
|---|---|---|
| **WIDTH** | Off / On | Turns the module on. |
| **MOD LOW / MOD MID / MOD HIGH** | Off / On; Mid and High on | Which bands follow the width curve. The others keep their width. |
| **LOW MONO** | Off / On, On | Keeps the Low band in mono, which keeps bass solid in clubs and on mono speakers. Works in 3 BANDS mode only. |

### Page 02: GLOBAL

| Control | Range, default | What it does |
|---|---|---|
| **RATE** | 1/16 … 4 bars, 1/4 | Same as the header's RATE. |
| **MODE** | Full band, 3 bands | Same as the header's band button. |
| **LOW X** | 30 Hz–1 kHz, 200 Hz | Crossover between Low and Mid. |
| **HIGH X** | 1–16 kHz, 2.5 kHz | Crossover between Mid and High. |
| **SMOOTH** | 0.1–5 ms, 1 ms | Smooths sharp steps in the curves so they don't click. Shorter is snappier, longer is softer. |
| **MIX** | 0–100 %, 100 % | Dry/wet for the whole plugin. |
| **OUTPUT** | −24 to +12 dB, 0 dB | Output level. |

### Page 03: TRIGGER

| Control | Range, default | What it does |
|---|---|---|
| **SYNC** | Host, MIDI, Audio; Host | **Host**: the LFO follows the song grid. **MIDI**: each MIDI note restarts the cycle, sample-accurately; route a MIDI track to the plugin. **Audio**: each transient on the detector input restarts the cycle. |
| **1-SHOT** | Off / On | In MIDI and Audio modes, play the curve once per trigger and hold its last value. This is classic duck-on-every-kick. |
| **SOURCE** | SC In, Main; SC In | Which signal the detector listens to: the sidechain input or the plugin's own input. |
| **DETECT** | Peak, RMS | How the envelope follower measures level: **Peak** reacts to every peak, **RMS** follows the average loudness. |
| **ATTACK** | 0.1–200 ms, 5 ms | How fast the envelope follower rises. |
| **RELEASE** | 5–2000 ms, 120 ms | How fast it falls. |
| **GAIN** | −24 to +24 dB, 0 dB | Boosts or cuts the detector signal before the follower. Raise it if the ENV meter barely moves. |
| **THRESH** | 1–24 dB, 6 dB | How far a hit must jump above the recent level to count as a trigger. Lower catches softer hits; higher ignores everything but strong ones. |
| **HOLD** | 10–1000 ms, 100 ms | After a trigger, ignore new hits for this long. Prevents double triggers on one hit. |
| **E>DEPTH** | −100 to +100 %, 0 % | Envelope to band depth. Positive: the louder the detector signal, the stronger the shaping. Negative: the louder it is, the weaker the shaping. |
| **E>RATE** | 0–100 %, 0 % | Envelope to LFO speed, up to 4× faster at full level. Works in MIDI and Audio modes only. |

### Bottom line

| Control | What it does |
|---|---|
| **Hint line** | Shows the editor's mouse shortcuts, a control's range while you type, or a short notice. |
| **V…** | Plugin version. |
| **100%** | Window zoom menu (75–150 %). |

## Build

You need Rust 1.95 or later and, on macOS, the Command Line Tools.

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

Debug builds abort if `process()` allocates (`assert_process_allocs`). CI builds debug bundles and runs both validators on them, so an allocation on the audio thread fails the build.

CI also runs [pluginval](https://github.com/Tracktion/pluginval) at strictness 10 on the VST3 and [clap-validator](https://github.com/free-audio/clap-validator) on the CLAP bundle, with no tests excluded.

Releases are built by the Release workflow (`.github/workflows/release.yml`): pushing a `v*` tag that matches the version in `Cargo.toml` runs the full CI on the tag, then builds the bundles, writes `SHA256SUMS.txt` and publishes them. Running the workflow by hand with an existing tag rebuilds that release's files.

## Source and credits

Built on [nice-plug](https://codeberg.org/RustAudio/nice-plug) (ISC), the maintained fork of nih-plug, and its egui adapter.

The palette, the 6×11 bitmap glyphs (`src/gui/font.rs`) and the chanterelle illustration (`src/gui/plate.raw`) come from [glad2os/comfyui-phosphor-lcd](https://github.com/glad2os/comfyui-phosphor-lcd), released under GPL-3.0. The editor layout follows [Phosphor Kick](https://github.com/glad2os/phosphor-kick).

WaveSculpt is licensed under GPL-3.0-or-later, see [LICENSE](LICENSE).

## Руководство на русском

### Зачем нужен плагин

WaveSculpt двигает звук в такт трека. Вы рисуете один цикл кривой, он повторяется в темпе песни, а кривая управляет эффектом: громкостью каждой полосы, частотой фильтра, силой перегруза, положением в стереопанораме. Для чего это обычно нужно:

- **Сайдчейн-«качание» без сайдчейна.** Кривая громкости с провалом на каждую долю заставляет пэд или бас «дышать» под бочку. В режиме Audio Trigger провал идёт за настоящей бочкой, а не за сеткой.
- **Пригибание только части спектра.** В режиме 3 полос можно пригибать под бочку только низ баса, не трогая его середину и верх.
- **Ритмическое движение.** Проходы фильтра, рубленый гейт, тремоло, автопанорама, расширение стерео на слабую долю, перегруз или биткраш на одном шаге такта.
- **Статтер и плёночные эффекты.** Модуль Time по форме кривой прыгает назад во времени, замедляет звук до остановки или проигрывает его задом наперёд.

### Установка

1. Распакуйте архив из [релиза](https://github.com/glad2os/wavesculpt/releases/latest). Скопируйте `wavesculpt.vst3` в `~/Library/Audio/Plug-Ins/VST3/`, а `wavesculpt.clap` в `~/Library/Audio/Plug-Ins/CLAP/`.
2. Перезапустите DAW и пересканируйте плагины. WaveSculpt — аудиоэффект: ставьте его на аудиодорожку или шину.

Сборка подписана ad-hoc и не нотаризована Apple, поэтому macOS может заблокировать скачанный плагин. Снимите карантин командой ниже или [соберите плагин из исходников](#build):

```bash
xattr -dr com.apple.quarantine ~/Library/Audio/Plug-Ins/VST3/wavesculpt.vst3 ~/Library/Audio/Plug-Ins/CLAP/wavesculpt.clap
```

### Как это устроено

1. **Одни часы LFO.** У всех кривых общая фаза. По умолчанию она идёт по сетке DAW, но может перезапускаться MIDI-нотой или ударом в аудио. **RATE** задаёт длину одного цикла.
2. **Девять кривых.** Каждая идёт от 0 (низ) до 1 (верх) на протяжении цикла:
   - **LOW, MID, HIGH** — громкость своей полосы;
   - **TIME, FILT, DRIVE, CRUSH, PAN, WIDTH** — модуль с тем же названием.
3. **Цепочка модулей.** По умолчанию сигнал идёт `IN → TIME → DRIVE → CRUSH → FILTER → PAN → VOL+WID → OUT`, порядок можно менять. **VOL+WID** делит сигнал на полосы, применяет к ним кривые громкости и ширину и складывает обратно.
4. **Модули эффектов изначально выключены.** На новом экземпляре работают только кривые громкости полос. Модуль включается переключателем на странице `01`.
5. **Задержка.** Плагин не сообщает DAW о задержке. Оверсэмплинг Drive 2x и 4x задерживает сигнал примерно на 3–5 сэмплов, Time — на 2 сэмпла (меньше 0.1 мс при 48 кГц). Задержка немного зависит от частоты, поэтому не компенсируется.

### Элементы управления

Окно состоит из четырёх рядов: заголовок, редактор кривой с осциллографом, цепочка модулей и три страницы ручек. В нижней строке — подсказки и кнопка масштаба.

#### Основы работы

- **Ручки.** Тяните вверх или вниз. Shift — точная настройка, двойной щелчок — значение по умолчанию, колесо мыши — шаг 1 %.
- **Переключатели.** Щелчок — следующее значение, правый щелчок — предыдущее.
- **Ввод с клавиатуры.** Щёлкните по значению под ручкой и введите число:
  - Enter применяет, Esc отменяет;
  - Tab и Shift+Tab переходят к следующей или предыдущей ручке, в том числе на следующую страницу;
  - нижняя строка показывает диапазон параметра.

  Понимает `2.5k` или `2.5 kHz`, `200 Hz`, `-6 dB`, `50` или `50 %`, `12,5 ms`, а на переключателях — название значения, например `notch` или `on`. Некоторые DAW забирают клавиатуру себе; в Live включите ввод с клавиатуры для окон плагинов.
- **Масштаб.** Кнопка `100%` в правом нижнем углу открывает меню 75 / 100 / 125 / 150 %. Масштаб сохраняется в проекте. Размер окна меняет DAW, и она может отказать.

#### Заголовок

| Элемент | Что делает |
|---|---|
| **`<` RATE `>`** | Длина цикла LFO: 1/16, 1/8, 1/4 (по умолчанию), 1/2, 1 такт, 2 такта или 4 такта. Стрелки листают список, щелчок по кнопке тоже. |
| **3 BANDS / FULL BAND** | **3 BANDS** делит сигнал на полосы Low, Mid и High, у каждой своя кривая громкости. **FULL BAND** обходит кроссовер: вкладка LOW называется **VOL**, и её кривая задаёт громкость всего сигнала. |
| **Статус** (справа) | Только индикатор. **> PLAY** — DAW играет, LFO привязан к её сетке. **FREE RUN** — транспорт остановлен, LFO идёт сам в темпе DAW. **`* TRIG *`** мигает при каждом срабатывании триггера. |
| **LFO SHAPER / … BPM** | Темп DAW, по которому идёт LFO. |

#### Панель огибающей (слева)

| Элемент | Что делает |
|---|---|
| Индикатор и число **ENV** | Уровень огибающей (envelope follower) от 0 до 1 после **GAIN** со страницы триггера. От него работают **E>DEPTH** и **E>RATE**. |
| **TRIG** | Только индикатор: мигает при каждом MIDI- или аудиотриггере. |
| **SYNC …** | Только индикатор: текущий режим синхронизации LFO (HOST, MIDI или AUDIO). |

#### Редактор кривой и осциллограф

| Элемент | Что делает |
|---|---|
| **Вкладки кривых** | **LOW, MID, HIGH, TIME, FILT, DRIVE, CRUSH, PAN, WIDTH.** В режиме Full band вкладка LOW называется **VOL**. Щелчок открывает кривую для редактирования и её страницу `01`. Залитая вкладка — выбранная. Яркая надпись — кривая работает; тусклая — модуль выключен, полоса в обходе (bypass) или не используется в режиме Full band. |
| **График** | По X — позиция в цикле, по Y — значение кривой от 0 до 1. Выбранная кривая нарисована сплошной линией, остальные — точками. Под ней осциллограф: вход точками, выход залитым контуром. Так видно, что кривые делают со звуком. Вертикальный пунктир с треугольником — плейхед. |
| **Редактирование кривой** | Тяните узел или ручку, чтобы сдвинуть. Двойной щелчок по пустому месту добавляет узел, до 64 на кривую. Правый щелчок по узлу удаляет его, по ручке — выпрямляет сегмент. Первый и последний узлы двигаются по вертикали вместе, чтобы цикл замыкался без скачка. |
| **PHASE / X Y** (справа вверху) | Позиция плейхеда в цикле. Когда курсор на узле или вы его тянете — координаты X и Y узла. |

Что значат 0 и 1 для каждой кривой:

| Кривая | Низ (0) | Верх (1) |
|---|---|---|
| LOW, MID, HIGH | полоса приглушена на величину **DEPTH** | полная громкость |
| TIME | дальше всего в прошлое, на величину **RANGE** | живой звук |
| FILT | срез на **MIN** | срез на **MAX** |
| DRIVE | перегруз **MIN** | перегруз **MAX** |
| CRUSH | чистый звук | полные **BITS** и **RATE** |
| PAN | влево (0.5 — центр) | вправо |
| WIDTH | моно (0.5 — без изменений) | вдвое шире |

У кривой TIME важна не только высота, но и наклон. Горизонтальная линия играет звук обычно. Спадающая — замедляет его до остановки или проигрывает назад. Вертикальная ступенька переносит головку воспроизведения — получается статтер.

#### Цепочка модулей

| Элемент | Что делает |
|---|---|
| **IN > … > OUT** | Порядок, в котором сигнал проходит модули. Щелчок по модулю выбирает его кривую и страницу. Тусклый модуль выключен. |
| **`<` `>`** | Сдвигают выбранный модуль на место раньше или позже. Переход идёт плавно, около 10 мс, без щелчка. |
| **RESET** | Возвращает порядок по умолчанию: TIME, DRIVE, CRUSH, FILTER, PAN, VOL+WID. |

#### Страница 01: выбранная кривая

Содержимое первой страницы зависит от выбранной кривой.

**LOW, MID, HIGH (громкость полосы)**

| Элемент | Диапазон, по умолчанию | Что делает |
|---|---|---|
| **DEPTH** | 0–100 %, 100 % | Насколько кривая может приглушить полосу. При 100 % низ кривой — тишина, при 50 % — половина громкости, при 0 % кривая ничего не делает. |
| **BAND MIX** | 0–100 %, 100 % | Dry/wet только для этой полосы. |
| **BYPASS** | Off / On | Пропускает полосу без обработки. |

**TIME (статтер, заморозка, реверс)**

| Элемент | Диапазон, по умолчанию | Что делает |
|---|---|---|
| **TIME** | Off / On | Включает модуль. |
| **RANGE** | 0–1 цикла, 0.5 | Насколько далеко в прошлое уходит низ кривой, в долях цикла LFO. |
| **MIX** | 0–100 %, 100 % | Dry/wet. |
| **X-FADE** | 2–5 мс, 3 мс | Кроссфейд при прыжке головки. Длиннее — мягче, короче — резче. |

**FILTER (фильтр)**

| Элемент | Диапазон, по умолчанию | Что делает |
|---|---|---|
| **FILTER** | Off / On | Включает модуль. |
| **TYPE** | Low-pass, High-pass, Band-pass, Notch | Тип: срез верха, срез низа, полосовой или режекторный. |
| **SLOPE** | 12 dB, 24 dB | Крутизна среза на октаву. |
| **MIN** | 20 Гц–20 кГц, 200 Гц | Частота среза внизу кривой. |
| **MAX** | 20 Гц–20 кГц, 12 кГц | Частота среза вверху кривой. Между MIN и MAX частота меняется равномерно по октавам. |
| **RESO** | 0–100 %, 20 % | Резонанс — подъём на частоте среза. |
| **MIX** | 0–100 %, 100 % | Dry/wet. |

**DRIVE (перегруз)**

| Элемент | Диапазон, по умолчанию | Что делает |
|---|---|---|
| **DRIVE** | Off / On | Включает модуль. |
| **TYPE** | Soft Clip, Hard Clip, Tube, Sine Fold | Характер: мягкое ограничение, жёсткое, асимметричное «ламповое» или заворот волны с яркими гармониками. |
| **OVERSMPL** | Off, 2x, 4x; 2x | Передискретизация. Чем выше, тем меньше грязных призвуков (алиасинга) и выше нагрузка на процессор. |
| **MIN** | 0–48 дБ, 0 дБ | Перегруз внизу кривой. |
| **MAX** | 0–48 дБ, 18 дБ | Перегруз вверху кривой. |
| **MIX** | 0–100 %, 100 % | Dry/wet. |

**CRUSH (биткрашер)**

| Элемент | Диапазон, по умолчанию | Что делает |
|---|---|---|
| **CRUSH** | Off / On | Включает модуль. |
| **BITS** | 1–24 бит, 8 бит | Разрядность вверху кривой. Меньше бит — больше шума и грязи. Внизу кривой звук всегда чистый. |
| **RATE** | 50 Гц–48 кГц, 8 кГц | Частота дискретизации вверху кривой. Ниже — более лоу-файный, металлический звук. |
| **LINEAR** | Off / On | Соединяет удержанные отсчёты прямыми, а не ступеньками: звук мягче, меньше жужжания. |
| **MIX** | 0–100 %, 100 % | Dry/wet. |

**PAN (панорама)**

| Элемент | Диапазон, по умолчанию | Что делает |
|---|---|---|
| **PAN** | Off / On | Включает модуль. |
| **MODE** | Equal Power, Haas | **Equal Power** сдвигает стереокартину с постоянной громкостью. **Haas** сдвигает её небольшой задержкой одной стороны: звучит шире и естественнее в наушниках. |
| **DEPTH** | 0–100 %, 100 % | Насколько далеко кривая может увести звук в сторону. |
| **HAAS** | 0–20 мс, 10 мс | В режиме Haas — задержка в крайних точках кривой. |

**WIDTH (ширина стерео)**

| Элемент | Диапазон, по умолчанию | Что делает |
|---|---|---|
| **WIDTH** | Off / On | Включает модуль. |
| **MOD LOW / MOD MID / MOD HIGH** | Off / On; Mid и High включены | Какие полосы следуют кривой ширины. Остальные сохраняют свою ширину. |
| **LOW MONO** | Off / On, On | Держит полосу Low в моно, чтобы бас оставался плотным в клубе и на моноколонках. Работает только в режиме 3 BANDS. |

#### Страница 02: GLOBAL

| Элемент | Диапазон, по умолчанию | Что делает |
|---|---|---|
| **RATE** | 1/16 … 4 такта, 1/4 | То же, что RATE в заголовке. |
| **MODE** | Full band, 3 bands | То же, что кнопка полос в заголовке. |
| **LOW X** | 30 Гц–1 кГц, 200 Гц | Граница между Low и Mid. |
| **HIGH X** | 1–16 кГц, 2.5 кГц | Граница между Mid и High. |
| **SMOOTH** | 0.1–5 мс, 1 мс | Сглаживает резкие ступеньки кривых, чтобы не было щелчков. Короче — чётче, длиннее — мягче. |
| **MIX** | 0–100 %, 100 % | Dry/wet всего плагина. |
| **OUTPUT** | −24…+12 дБ, 0 дБ | Выходная громкость. |

#### Страница 03: TRIGGER

| Элемент | Диапазон, по умолчанию | Что делает |
|---|---|---|
| **SYNC** | Host, MIDI, Audio; Host | **Host** — LFO идёт по сетке песни. **MIDI** — каждая MIDI-нота перезапускает цикл с точностью до сэмпла; направьте на плагин MIDI-дорожку. **Audio** — цикл перезапускает каждый удар (транзиент) на входе детектора. |
| **1-SHOT** | Off / On | В режимах MIDI и Audio кривая проигрывается один раз на триггер и замирает на последнем значении. Классическое пригибание на каждую бочку. |
| **SOURCE** | SC In, Main; SC In | Что слушает детектор: сайдчейн-вход или собственный вход плагина. |
| **DETECT** | Peak, RMS | Как огибающая меряет уровень: **Peak** реагирует на каждый пик, **RMS** — на среднюю громкость. |
| **ATTACK** | 0.1–200 мс, 5 мс | Как быстро огибающая растёт. |
| **RELEASE** | 5–2000 мс, 120 мс | Как быстро она спадает. |
| **GAIN** | −24…+24 дБ, 0 дБ | Усиливает или ослабляет сигнал детектора перед огибающей. Поднимите, если индикатор ENV почти не двигается. |
| **THRESH** | 1–24 дБ, 6 дБ | На сколько удар должен подпрыгнуть над недавним уровнем, чтобы считаться триггером. Ниже — ловит слабые удары, выше — только сильные. |
| **HOLD** | 10–1000 мс, 100 мс | После срабатывания новые удары игнорируются столько времени. Защищает от двойных срабатываний на одном ударе. |
| **E>DEPTH** | −100…+100 %, 0 % | Огибающая → глубина полос. Плюс — чем громче сигнал детектора, тем сильнее обработка. Минус — чем громче, тем слабее. |
| **E>RATE** | 0–100 %, 0 % | Огибающая → скорость LFO, до 4 раз быстрее на полном уровне. Работает только в режимах MIDI и Audio. |

#### Нижняя строка

| Элемент | Что делает |
|---|---|
| **Строка подсказок** | Подсказки по мыши, диапазон параметра во время ввода или короткое сообщение. |
| **V…** | Версия плагина. |
| **100%** | Меню масштаба окна (75–150 %). |
