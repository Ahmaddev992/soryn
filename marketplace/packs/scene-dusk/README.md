# Scene Dusk

A calm dusk look for the wgpu scene: one validated preset, applied
through the `scene.preset.apply` registry capability. The data pack in
the first-party set — no script, no paths, no model: one preset file
and the scene's own look.

## What it ships

`dusk.preset.toml` — a schema-1 scene preset: a warmer gradient, a
dimmer particle field, a slightly zoomed camera, and a smaller,
slower particle field (128 particles, seed 11). The preset loader
(the shared `soryn-scene-preset` crate — the same implementation the
renderer applies) validates it: unknown fields are typed rejections,
shader source can never load from a preset, and motion policy stays
OS-driven — under reduced motion the field freezes regardless of what
the preset asks for.

## Capabilities it asks for

`scene_presets = ["dusk.preset.toml"]` — the declaration requests the
`scene.preset` scope (the approval flow shows it before anything is
granted), and the review pipeline's `scene_presets_valid` check
validates the file through the shared loader at submit time. A pack
without the declaration cannot apply presets: the capability is
denied typed, never silently.

## Why a data pack, not a script

The three seeded packs before it are scripts (two Lua automation
packs, one Rhai facade pack). A scene pack is data: the pack format
(`.sorynplug` v1) already carries arbitrary package entries, so the
preset rides as a `<name>.preset.toml` data file — validated by the
review pipeline at submit and by the loader at apply. There is no
code to sandbox because there is no code at all.
