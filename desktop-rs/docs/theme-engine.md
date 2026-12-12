# Desktop theme engine

The Rust desktop offers 26 presets. Open **Settings → Appearance → Theme** or
search for **reading theme** in **Ctrl+K**. The picker shows the active choice,
a sample of each palette, its typeface and a description. Search also matches
material, density, stream and type categories. Enter applies the selection to
the running window. Left and right step through presets from Settings.

## Edit one theme

**Theme Studio** in Settings or Ctrl+K starts with a copy. Paste one JSON
object or a TOML document, or open a local file. The sample and measurements
update as the source changes. An invalid draft remains editable. Apply commits
one custom slot and selects it. Cancel discards a draft. The slot keeps a
stable internal id of `custom` even if the source came from a preset.

The document and selection travel together in a locked settings update. A
concurrent replacement prompts for a fresh decision. When the slot has font
or color overrides, the action explicitly offers to clear those overrides.
Other presets retain their overrides. An unwritable settings file leaves the
editor open. In memory-only sessions the choice lasts for that process.
Export settings includes the custom document with its selection.

Use any single object in [personalities.json](../core/src/personalities.json)
as a complete example. In TOML, write the top-level values first and the
grammar under `[grammar]`. Spellings and case are significant. The schema
requires the following groups.

- Identity uses `id` (lowercase ASCII, digits and hyphens), `label` and `detail`.
- Reading uses an ordered `fontFamilies` array, `fontPixelSize` from 15 to 18,
  a pixel `measure` and a boolean `light`. The nominal measure is 55–95
  characters at an estimated advance of 0.5 em or 0.6 em for a mono face.
  The installed family and actual glyph widths depend on the machine.
- Opaque color values accept `#RRGGBB` or an OKLCH array with lightness
  0–1, nonnegative chroma and hue in degrees. The scrim also accepts
  `#AARRGGBB`. An out-of-gamut triple fails before conversion. The compiler
  measures the final 8-bit display values.
- Surfaces use `window`, `background`, `sunken`, `raised`, `control`, `hover`,
  `bubble`, `dangerSurface`, `border`, `rule`, `shadow` and `scrim`.
- Content uses `text`, `chromeText`, `mutedText`, `faintText`, `secondary`,
  `link`, `accent`, `accentText`, `focus`, `danger`, `success`, `warning`,
  `selection` and `selectedText`.
- The top-level `radius` must equal `grammar.inner + grammar.inset`.
  Geometry uses even inner radii 0–16, even insets 0–8, a stroke of 1 or 2
  and even targets 32–48. The header must also fit the largest tested type.
- Material is `flat`, `lifted`, `recessed` or `glass`. Rhythm is `compact`,
  `regular` or `airy`. Stream is `editorial`, `bubble` or `log`. Chrome is
  `sans`, `mono` or `serif`. Avatar is `round`, `soft` or `tile`. All five
  field names are lowercase.
- Type uses `weight` 500–800, `tracking` −0.5–1, `ratio` 1.125–1.333,
  `leading` 1.35–1.6 and `uiLeading` 1.2–1.4. Duration is an integer
  `duration` in milliseconds from 80 to 400, with `damping` 0.8–1.2.

## Build and runtime

The core build script loads both catalogs with `beauty-compiler`. Validation
rejects missing or unknown fields, duplicate or reserved catalog ids, and
violations of the color and geometry checks. Generated Rust provides a typed
`Grammar` and byte-exact `Paint` for each id. The normalized catalog retains
the existing reading-theme metadata API. The app and component lab build
scripts generate the Slint defaults and length scales in their own OUT_DIR.
No generated file is written into the source checkout.

The runtime feeds Paint into Palette and Grammar into Design. Look carries
the user's scale and layout preferences. The same row layout measures and
draws a transcript. Its cache key includes theme geometry. Portrait cache keys
include the silhouette. The Studio validator is the same Rust function the
build calls. The Slint syntax audit is a build-only dependency.

To add a feature, compose `Surface`, `Panel`, `Row`, `Chip`, `Button`, `Badge`,
`Composer`, `MessageBubble` and `SectionHeader` from `ui/primitives.slint`.
Use their state and tone properties. Keep input handling, accessible names,
focus and callbacks in the feature. Choose spacing from `Space`, fixed
extents from `Grid` in `@beauty/tokens.slint`, fonts from `ChromeText` or
`ChatText`, and motion from `Look` or `Design`. Keep preset ids out of
feature components. Every file under `slint-app/ui`, including unreferenced
components, passes through the Slint parser. Nonzero raw length literals,
literal colors, direct color constructors and unapproved animation timings
fail the build. Media mattes and optical stroke widths live in the generator.

## What is measured

- Body and chrome require WCAG 7:1 and absolute APCA Lc 75. Secondary and
  signal colors require 4.5:1 and Lc 60. Focus requires 3:1 and Lc 45 on
  interactive surfaces, plus 3:1 against the border. The selection fill must
  differ from surrounding surfaces by at least 0.04 OKLab lightness and 8
  CIEDE2000 units. No legacy preset is exempt.
- Adjacent sunken, window, raised and control layers need a directed lightness
  step of at least 0.018. The direction reverses for light themes. Chromatic
  status hues need 30° of separation. Five signal pairs need ΔE00 ≥ 12 under
  normal vision and three simulated color-vision deficiencies.
- The sidebar proof checks header line and target space at the worst width
  and scale endpoints. The renderer checks actual instances at 100% and 125%
  chrome size and chat zoom. Preset guarantees apply before deliberate personal
  font or color overrides. Studio rejects invalid color combinations.
- Plain prose uses font metrics to scale its line height. Rich styled text
  retains the toolkit's shaping and line metrics. The glass treatment uses a
  tinted translucent gradient. The geometry tests cover named regions and
  measured visible rows. Arbitrary text, translations and every possible
  combination of manual settings are outside that evidence.

## Reproduce on the build machine

From `desktop-rs`, use the remote build wrapper for Rust and Slint. The
prebuilt E2E binary is required by the render driver. On that same build
machine, `tools/visual-matrix OUT` drives seven real screens for every preset
and all three sidebar modes at both scales. It uses a private D-Bus and a
fake Host. Organization data is synthetic. The matrix records frame numbers,
logical boxes, pixel ranges, file hashes and exit statuses. Supply
`CLARP_VISUAL_REVISION` with the source revision for the report.

The core `theme_proofs` example emits JSON. With that output and the matrix,
`tools/theme-showcase OUT/manifest.json proofs.json report.html` verifies
the captures and builds the offline comparison with FFmpeg. Add
`--studio DIR` for the screenshots from the separate `theme-studio` check.
