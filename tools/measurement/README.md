# Offline measurement reports

## E6 frame pacing and host work

```sh
cargo run --locked -p kf-cli -- measure pacing /path/to/session-directory --refresh-hz 165
```

Supply a finalized KFLOG file or directory. A recovered session with a valid
sidecar is readable, and the report gives its end reason and loss counts.

- **Frame intervals** use adjacent numbered frames while the simulation is
  active. Host start and actual presentation intervals are separate. A missing
  presentation timestamp leaves that interval out, and rAF never substitutes
  for display refresh or actual presentation time.
- **Frame work** reports recorded host CPU and optional GPU work. Host start to
  submit measures the span between those two timestamps.
- **Last drained input age** uses the receipt timestamp of the last event
  consumed by each active drain, matched by source and sequence number. The
  report includes how many drains lacked a receipt match. This distribution
  describes the cutoff age of the final receipt per drain.
- **Pacing threshold** is 1.5 times the refresh period. Supply `--refresh-hz`
  to override the recorded frequency. Otherwise the command prefers measured
  refresh and then a declared display refresh from the header. Host intervals
  above the threshold count late host frames. Presentation intervals require
  reported presentation times. Panel repeats require optical measurements.

All distributions use nanoseconds, sample standard deviation, and nearest-rank
percentiles. Empty samples or absent evidence give null statistics.

## E5 photodiode latency

```sh
cargo run --locked -p kf-cli -- measure latency tools/measurement/rig-fixture.json
```

The fixture exercises the report with synthetic data. A real run supplies a
JSON object of the same version with `source_kind` set to `physical`, its rig
and firmware identifiers, the condition description, and its clock period in
nanoseconds. Each trial has `input_tick` for the emission of the test event and
`photon_tick` for the first detected light change. Write `null` for a timeout.
The exporter must extend the counter across any wrap and use one hardware
clock for both edges. Trials must be ordered and separated.

An optional `led_loopback` object carries the reference procedure and samples.
Each sample gives its independently known `expected_delay_ns`, `start_tick`,
and `detected_tick`. The report compares absolute errors with the E5 self-test
limit of 100,000 ns. The verdict is null when clock resolution is coarser than
the limit. `meets_minimum_responses` checks sample count against 500 completed
responses. Rig setup, randomized timing, and per-configuration baseline
collection require physical verification. The CLI reports the kind supplied by
the rig export and preserves `synthetic_fixture` in its output.

### Native display stimulus

```sh
cargo run --release --locked -p kf-trainer -- --latency-patch
```

Select **Practice with mouse** in a click-based scenario to start a trial without recording. The optical test
window shows a black square near the bottom right. A left press accepted by
the simulation changes the patch to white in that frame. The host requests a
100 ms white pulse. Let the photodiode return to dark before starting each
trial. Keep the patch position fixed across runs since scan-out timing can
depend on the sensor's display row.

`--latency-patch` can also accompany `--x11-device ID` for an explicitly
started recording. The session header and `render_state` record the patch
version, `[left, top, width, height]` in physical surface pixels and nominal
host hold. Physical latency still comes from the rig's emitted-input tick and
photodiode edge. Host frame intervals and submit timestamps belong to E6.

The remaining hardware work includes an MCU exporter, board calibration, and
a verified photodiode and LED loopback run.

## Portable rig core

`rig_core.rs` provides allocation-free, `no_std` clock extension, optical
trial state, seeded inter-trial spacing, and deterministic count patterns for
an eventual board adapter. Run its tests and compile the Cortex-M4 target with
the pinned Rust toolchain from the repository root:

```sh
rustc --edition 2024 --test tools/measurement/rig_core.rs -o /tmp/kineforge-rig-core-tests
/tmp/kineforge-rig-core-tests
rustc --edition 2024 --crate-type lib --target thumbv7em-none-eabihf \
  tools/measurement/rig_core.rs -o /tmp/libkineforge_rig_core.rlib
```

The adapter supplies an extended counter and comparator edges from the same
clock. Sample a wrapping 32-bit counter before half its range has elapsed and
service hardware-captured edges in timestamp order. Check that the sensor has
returned to dark before every trial. Time the actual test input transmission
or LED emission and call `emitted` with that captured tick. `TrialResult`
stores the first light tick or an explicit timeout. LED loopback keeps the
independent expected delay in the result. A loopback timeout is a failed
acquisition to record before attempting to export a valid reference series.

The count source accepts 125, 500, 1000, 4000, and 8000 Hz requests up to the
adapter's demonstrated polling limit. The bench switch must be closed during
explicit arming and each poll. A missing switch or a missed endpoint slot ends
the stream. The adapter must log any failed transmission after a poll and
verify the transmitted counts and cadence against the requested pattern.

RP2040 and nRF52840 offer full-speed USB for the report rates through 1 kHz.
Teensy 4.1 offers a high-speed device interface for experimenting with higher
rates. Actual HID cadence depends on its endpoint configuration and host
polling. [RP2040 specification](https://www.raspberrypi.com/products/rp2040/specifications/) · [nRF52840 USB peripheral](https://docs.nordicsemi.com/r/bundle/ps_nrf52840/page/usbd.html) · [Teensy 4.1 USB](https://www.pjrc.com/store/teensy41.html)

The source can be built for Cortex-M4. A board adapter needs an identified
development board, its USB and timer support, a comparator input for the
photodiode, and a switch input for count-pattern arming. Board verification
includes testing timestamp order across wrap, supervising queue failures and
USB cadence, verifying reference LED loopback, and collecting a full optical
baseline at each selected configuration.
