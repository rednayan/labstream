# Benchmarks and hardware validation

This page reports bare-metal benchmark results against a pinned build of C++
`sccn/liblsl` (`e651023c`) and live validation against a commercial wireless
Bluetooth EEG amplifier over a local area network.

All tests run on bare-metal Linux (8 cores, kernel `6.16.3-76061603-generic`)
with zero container overhead. The harness compiles each C benchmark worker
twice (`-O2`), once against `conformance/.build/install/lib/liblsl.so` and once
against `target/release/liblsl.so`.

## 1. Transport latency (`shm/1` and `dgram/1`)

- **Local IPC (`B1`):** 64 channels at `1000 Hz`, chunk size 1, outlet and
  inlet pinned to separate CPU cores with `taskset`. `labstream shm/1` lowers
  median latency from `592.0 us` to `2.0 us` and `p99` from `1023.1 us` to
  `34.5 us`.
- **Lossy Wi-Fi (`B3`):** 8 channels at `512 Hz` across an isolated Linux
  network namespace (`unshare -Urn` + `veth` + `tc netem delay 20ms 5ms loss
  1%`). `labstream dgram/1` lowers `p50` latency from `36.9 ms` to `20.1 ms`
  and `p99` from `74.3 ms` to `40.3 ms`.

![Transport Latency: Local IPC and Lossy Wi-Fi](assets/benchmarks/fig1_transport_benchmarks.svg)

## 2. Live wireless EEG hardware validation over LAN

A commercial wireless Bluetooth EEG amplifier (8-channel `float32` ExG at
`250 Hz` and `1000 Hz`, plus a 13-channel `20 Hz` orientation stream) sent live
LSL streams from a remote desktop PC across a real LAN to `labstream`.

| Metric | 250 Hz (Open) | 1000 Hz (Open) | 1000 Hz (Saline, Un-railed) |
|---|---|---|---|
| **LAN Discovery** | 3 streams (auto) | 3 streams (auto) | 3 streams (auto) |
| **Burst Arrival (`p95`)** | `105.7 ms` | `42.3 ms` | `42.7 ms` |
| **Raw Step Error (`p99`)** | `85.6 ms` | `35.4 ms` | `35.7 ms` |
| **Live `comp/1` Wire Ratio** | `0.294x` (railed) | `0.293x` (railed) | **`0.665x` (33.5% saved)** |
| **Dual-Stream `SyncGroup`** | `250 + 20 Hz`: `0` gaps, `1.74%` CPU, `5.4 MB` | `1000 + 20 Hz`: `6,454` rows, `0` gaps, `3.49%` CPU, `6.4 MB` | `1000 + 20 Hz`: `6,451` rows, `0` gaps, `3.09%` CPU, `5.7 MB` |

Live `labstream relay --ws-port 8765` also forwarded `1,284` live EEG samples
(`52,692` bytes) over `ws/1` to a WebSocket client and returned `marker_ok =
true` on a browser-to-LSL marker round trip.

![Live Wireless EEG Timestamp Dejittering Over LAN](assets/benchmarks/fig3_live_wireless_dejitter.svg)

## 3. Live physical power-off dropout and recovery

During a 25-second `1000 Hz` dual-stream `SyncGroup` capture (`1000 Hz` ExG +
`20 Hz` orientation), the wireless amplifier powered off for ~8.8 seconds and
reconnected:

- **Baseline (`1–13 s`):** `11,935` aligned rows, `0` false gaps.
- **Amp off (`14–21 s`):** `SyncGroup` waited cleanly with no hang and no stale
  samples.
- **Reconnect (`22 s`):** `SyncGroup` isolated the exact `8.775 s` outage as
  `8,775` gap-masked rows (`NaN` + bit 0 set in `gap_mask`) and resumed live
  output.
- **Post-recovery (`23–24 s`):** `1,049` and `947` clean rows/s with `0` gaps.

![Live Physical Power-Off Dropout Isolation and Recovery](assets/benchmarks/fig4_live_dropout_recovery.svg)

## 4. Overnight live wireless EEG soak test (8 hours)

An 8.00-hour unattended overnight soak (`481` one-minute checkpoints) ran a
direct `labstream` inlet, a local `comp/1` probe, and a live dual-stream
`SyncGroup` (`8 ch @ 250 Hz` ExG with 6 electrodes in saline + 2 open, paired
with `13 ch @ 20 Hz` orientation) across a real LAN:

- **Continuous live streaming (`6.63 h`, until amp battery depleted):**
  `5,964,230` samples received (`100.00%` finite), `5,963,654` dual-stream
  `SyncGroup` aligned rows, `0` gaps, `3.74%` mean CPU, flat `7.33 MB` RSS,
  and flat `23` open file descriptors.
- **Lossless wire compression (`comp/1`):** `0.5973x` median ratio (`40.3%`
  wire reduction across 6.63 hours).
- **Cross-PC clock drift:** `+0.00 ms` to `+392.02 ms` (`~16.4 ppm`) tracked
  continuously with no jumps.
- **Post-battery survival (`82 min`):** zero crash, zero hang, bounded RAM
  (`8.76 MB` max) and file descriptors (`23–55`), clean exit at `8.00 h`.

![Overnight Live Wireless EEG Soak Test (8 Hours Over LAN)](assets/benchmarks/fig5_8hr_soak.svg)

## Reproduce locally

Build `labstream-capi` in release mode, then run the suites from the repository
root:

```sh
cargo build --release -p labstream-capi
python3 conformance/bench/run_bench.py
python3 conformance/bench/hypersync_bench.py
python3 conformance/bench/live_eeg_check.py --type EEG --secs 15
python3 conformance/bench/run_soak.py --hours 8 --interval 60
python3 conformance/bench/plot_results.py
```
