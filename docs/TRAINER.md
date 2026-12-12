# Run KineForge locally

Start the native trainer with `kf-trainer`. Select a scenario and choose
**Practice with mouse** for an unrecorded trial. Escape releases the cursor.
Recording from a selected X11 device uses the separate `--x11-device ID`
launch option and **Start recording** action. The browser has separate
**Run scripted trial** and **Practice with mouse** actions. The scripted trial
can be saved and analyzed locally. Mouse practice stays outside the session log.

Both trainers provide these presets.

| Preset | Scenario ID | Task |
| --- | --- | --- |
| Static Flick | `flick.static` | Click stationary targets in succession |
| Dynamic Flick | `flick.dynamic` | Click targets moving at a constant world velocity |
| Centre-out | `flick.centre_out` | Alternate between home and peripheral targets |
| Switching | `flick.switching` | Resolve several targets on screen at once |
| Reflex | `flick.reflex` | Click before a short target lifetime expires |
| Precision | `flick.precision` | Land shots on smaller targets |
| Smooth Tracking | `tracking.smooth` | Keep the crosshair on a smooth seeded path |
| Reactive Tracking | `tracking.reactive` | Keep the crosshair on a target that changes direction |

## Native scenarios and experiments

`--show-settings --scenario ID` prints the normalized scenario and scoring
objects, sensitivity, vertical FOV, and their SHA-256 fingerprint. Save the
`configuration.scenario` object as JSON to customize it and pass that path to
`--scenario`. A scenario file contains `id`, `version`, and a closed `config`.
Static flick v1 uses the existing `FlickConfig` fields. The other v1 presets
use `targets` (the same `FlickConfig`), `spacing_ms`, `motion_rad`,
`score_scale`, and `weight_accuracy`. `motion_rad` is the tracking amplitude
or the dynamic-flick speed in radians per second. Tracking score scales the
fraction of simulation ticks on target. Flick score scales kills per second
with optional accuracy weighting. Scores are reported for complete attempts.

```sh
kf-trainer --show-settings --scenario tracking.smooth
kf-trainer --synthetic /path/to/recordings --scenario tracking.smooth --seed 0x1234
kf-cli analyze /path/to/recordings/sessions/SESSION_ID
kf-cli export /path/to/recordings/sessions/SESSION_ID
```

`kf-cli schedule PLAN.json` prints the linked blocks and matched stimulus
seeds. Plan version 1 includes `id`, `protocol_version`, `participant`,
`session_index`, `seed` (hexadecimal), `block_order_scheme` (`ABBA`,
`latin_square`, or `randomized`), `counterbalance_index`, `conditions`,
`warmup_conditions`, `repeats`, and `prereg` (`hypothesis`, `primary_metric`,
`analysis_plan_sha256`, and `registered_at`). Use pseudonyms for participants.

`condition_configuration_sha256` can pin each condition to a fingerprint from
`--show-settings`, including any selected `--sensitivity` or `--vertical-fov`.
For a linked recording, add `--experiment PLAN.json --block INDEX --scenario
ID_OR_JSON`. The block supplies the seed. Fingerprint mismatches are refused
before recording. Unpinned settings are recorded as a protocol deviation.
The session header and derived metadata retain the block and warm-up flag.
