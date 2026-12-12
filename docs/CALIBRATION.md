# Offline ODD calibration and profiles

`kf-cli profile` converts or compares existing Open Directional DPI profiles.
The JSON dialect, orientation convention, and 28-byte representation follow
ODD. Binary comparison includes transient flags that ODD JSON omits.

```sh
kf-cli profile encode profile.json -o profile.bin
kf-cli profile decode profile.bin
kf-cli profile compare first.json second.bin
```

`kf-cli calibration report trajectories.json --seed 42` estimates directional
error and reports the held-out effect of applying the fitted gain to the
primary-motion count prefix. Results describe inferred open-loop behavior.
A dataset includes a `schema` of `kineforge-calibration-trials-v1`, `base_cpi`,
a `source` declaration, and `trials`. Each trial has `targetX`, `targetY`, and
`samples` with cumulative `x`, `y`, and `tMs` starting from the origin. Targets
and motion share relative HID axes and units. For a synthetic fixture,
declare `input_level: synthetic`, `evidence_class: simulated_truth`, and
`units: counts` in the source object.

Imported trajectory JSON carries declared provenance. It supports diagnostic
reports and the synthetic conformance fixture. It cannot authorize fitted
firmware profiles. Adjusted movement produces directional diagnostics with
null fit and holdout fields. Observed E8 recordings and a hardware comparison
are needed to qualify calibration for device use. [Experiment E8](EXPERIMENT_PLAN.md#e8--directional-dpi-calibration-validation) · [Upstream ODD calibration](https://github.com/0zLloen/open-directional-dpi/tree/3ea27cf/calibration/core)

## Direct wired profiles

In a browser with WebHID, open **ODD mouse profile** and select a compatible
wired device. The device chooser is explicit. You can download the active
binary profile or apply an existing binary in volatile memory. The upload
preserves the current enable and calibration-bypass flags and verifies the
profile by reading it back. This path supports direct Feature reports. The
wireless receiver and QMK raw-HID exchange require separate transports.
[WebHID specification](https://hid.spec.whatwg.org/)

The Linux CLI offers the same direct transport with the `odd-hid` feature.
It requires the explicit path of the dedicated ODD Feature interface. Use
`profile device-read DEVICE -o active.bin` to keep the current profile, or
`profile upload-volatile DEVICE profile.bin` to apply an existing binary.
The Linux package includes the feature. Both direct paths keep the current
enable/bypass settings and make no persistent flash changes.
