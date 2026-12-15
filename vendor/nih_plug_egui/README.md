# nih_plug_egui (vendored)

Copy of `nih_plug_egui` from [nih-plug](https://github.com/robbert-vdh/nih-plug) at rev `de42101`, ISC license (see `LICENSE`).

Changes:

- `EguiState::set_requested_size` is `pub` (upstream it is private), so the editor's zoom button can resize the window.
- `widgets/param_slider.rs`: `Stroke::new(1.0_f32, …)` instead of `1.0`, for a float-inference warning that a future Rust will turn into an error. The root `Cargo.toml` applies it with `[patch]`. Drop the copy when upstream exposes a public way to resize.
