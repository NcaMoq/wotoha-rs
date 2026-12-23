# AutoMix

AutoMix compares the outgoing and incoming tracks, creates a bounded set of transition candidates, and chooses a safe handoff. It may use tempo, beat phase, structure, cues, energy, vocal activity, loudness, and peak data when those inputs are available.

Missing or uncertain analysis removes candidates. It is not replaced with assumed ground truth.

## Transition types

- BeatMatched aligns observed beat timelines when timing, overlap, phase, source bounds, and gain checks pass.
- Crossfade overlaps tracks without claiming their beat grids align.
- Gapless changes tracks without overlap when a mix is unsuitable.

A fallback to Crossfade or Gapless is expected behavior.

## Planner modes

| Mode | Behavior |
| --- | --- |
| legacy | Compatibility planner; default authority |
| shadow | Runs V2 beside legacy for observation; legacy remains authoritative |
| v2 | Uses V2 only when explicitly configured |

Analysis-lab results do not change production behavior. Promotion requires a separate decision and regression coverage.

NeneEngine is still under development and is not selected by the production
AutoMix path. Existing comparison backends are collectively called the External
Engine in product-facing terminology.

Loudness normalization is disabled by default. When enabled, it uses available cached measurements and does not delay the first audible response. See [runtime.env.example](../runtime.env.example) for configuration.

Implementation is in crates/wotoha-core/src/automix, crates/wotoha-runtime, and crates/wotoha-voice. Research commands are in [analysis-lab.md](analysis-lab.md).
