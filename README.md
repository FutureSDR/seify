# Seify

Rust SDR hardware abstraction for applications that want one API over multiple
radio backends.

## What Seify Provides

A clear path towards a great Rust SDR driver ecosystem.

- One API for probing, opening, configuring, and streaming from SDR devices.
- Typed devices when an application wants a concrete backend.
- Type-erased devices when an application wants runtime driver selection.
- Capability-oriented channel APIs, so backends expose the controls they support.
- Feature-gated drivers, so each binary only includes the SDR backends it needs.
- SoapySDR support for broad hardware coverage and native Rust drivers where available.

The native Rust drivers are still experimental. For production use and the
widest set of stable hardware integrations, prefer the SoapySDR backend.

## Features

The default feature set is `soapy`.

Enable drivers explicitly in `Cargo.toml` or on the command line:

```bash
cargo check --no-default-features --features rtlsdr
cargo check --no-default-features --features hydrasdr,hackrf
```

Available features:

| Feature | Driver argument | Notes |
| --- | --- | --- |
| `dummy` | `driver=dummy` | Driver for unit tests. |
| `soapy` | `driver=soapy` | SoapySDR backend. Enabled by default. Requires SoapySDR system libraries. |
| `aaronia_http` | `driver=aaronia_http` | Aaronia HTTP backend. |
| `bladerf1` | `driver=bladerf` | Full-duplex bladeRF 1 RX/TX backend; native sync needs no runtime, native async requires `smol` or `tokio`; async WebUSB support on `wasm32-unknown-unknown`. |
| `hackrf` | `driver=hackrf` | Half-duplex HackRF RX/TX backend; async WebUSB support on `wasm32-unknown-unknown`. |
| `hydrasdr` | `driver=hydrasdr` | HydraSDR backend; async WebUSB support on `wasm32-unknown-unknown`. |
| `openhpsdr` | `driver=openhpsdr` | Native synchronous RX/TX over UDP for Hermes and Hermes-Lite 2 running Protocol 1. |
| `pluto` | `driver=pluto` | Native PlutoSDR IIO USB RX and configuration; sync, async, and WebUSB. TX is not implemented. |
| `rtlsdr` | `driver=rtlsdr` | RTL-SDR backend using `rtlsdr-nusb`; native sync/async and WebUSB support. |
| `uhd` | `driver=uhd` | USRP B2xx channel-zero RX using `uhd-rs`; native sync/async and WebUSB support. |
| `smol` / `tokio` | n/a | Pick one for async `nusb` runtime integration. |

For native async use with `nusb`-based drivers, enable exactly one of `smol` or
`tokio`. For example, native HackRF async support is enabled with `hackrf,smol`
or `hackrf,tokio`, and bladeRF 1 with `bladerf1,smol` or `bladerf1,tokio`.
That runtime feature is needed only to `.await` the driver: the blocking
`.wait()` path resolves nusb's USB operations inline, so bladeRF 1's synchronous
backend works with the bare `bladerf1` feature. WebAssembly uses WebUSB and
needs only the corresponding driver feature.

Automatic DC correction is enabled by default where the backend exposes it:
Pluto enables RF/baseband tracking, and Soapy enables automatic correction on
each supported RX/TX channel. UHD already enables AD936x tracking internally,
HydraSDR removes ADC DC during IQ conversion, and bladeRF applies available DC
calibration tables. The latter mechanisms are internal to their drivers and do
not expose Seify's automatic DC correction toggle.

## OpenHPSDR

The experimental `openhpsdr` backend implements
[OpenHPSDR Protocol 1](https://github.com/TAPR/OpenHPSDR-Firmware/tree/master/Protocol%201/Documentation)
and [Hermes-Lite 2 extensions](https://github.com/softerhardware/Hermes-Lite2/wiki/Protocol).
It supports Hermes (board ID 1) and Hermes-Lite 2 (ID 6, firmware major 40 or
later). It exposes one RX and one TX channel through `impls::OpenHpsdr` and
`DynDevice`. Protocol 2, timed operations and async streaming are unsupported.

```sh
cargo run --no-default-features --features openhpsdr --example probe -- --args driver=openhpsdr
cargo run --no-default-features --features openhpsdr --example rx_generic -- --args driver=openhpsdr,addr=192.168.1.100 --frequency 7100000 --sample-rate 96000
```

By default, discovery uses IPv4 broadcast on UDP port 1024, including the
broadcast addresses of active interfaces. Use `addr` for direct discovery,
`port` to override the port and `serial` to select a MAC such as
`00:11:22:33:44:55`. The optional `protocol` argument accepts `1`. Discovery
reports busy radios and opening one returns `Error::Busy`. On HL2, set
`n2adr=true` when using the N2ADR filter board to switch filters by frequency.

RX and TX have independent frequencies, both initially 7.1 MHz. Frequency
setters round to whole Hz. RX supports 48, 96, 192 and 384 kS/s and defaults
to 48 kS/s. TX always runs at 48 kS/s. Stop both streams before changing
the RX sample rate and stop TX before retuning it. Manual RX gain uses
`ATT` on Hermes (−31 to 0 dB) or `LNA` on HL2 (−12 to +48 dB) in 1 dB steps.
The controls report requested settings without hardware readback.

The first active stream starts the UDP session. Each packet carries 126
complex samples. Reads preserve partial packets and report `Error::Overrun`
on a gap or queue overflow. The next read starts at the new packet.
The background worker uses the radio's incoming packet clock to pace TX
and send control words even when the application only transmits.

**TX writes can produce RF.** Set the TX frequency before activation.
Use `tx_streamer_with_args(&[0], "drive=16,pa=false")` to specify the raw
drive byte (0–255, default 16) and the HL2 onboard amplifier (default off).
Only the upper four drive bits apply on HL2. Drive zero does not guarantee
silence. Activating a stream alone leaves MOX off. Writes enqueue normalized
complex samples. The worker clips each component to ±1, keys only for queued
packets and releases MOX when the queue runs dry. Set `end_burst` to pad a
partial packet with zeros. Call `deactivate()` to drain TX before stopping.
Dropping the stream cancels unsent samples. The last stream sends unkeyed
packets and a stop command. UDP cannot guarantee their delivery.

Run the loopback tests without a radio or opt into an RX-only hardware test
by setting the radio address.

```sh
cargo test --no-default-features --features openhpsdr --test openhpsdr
OPENHPSDR_ADDR=192.168.1.100 cargo test --no-default-features --features openhpsdr --test openhpsdr_hardware -- --ignored --nocapture
```

## PlutoSDR

The `pluto` backend uses the published Rust `plutosdr-rs` driver from crates.io.
No libiio, libusb, SoapySDR, or USB Ethernet transport is involved in this backend.

Enable `pluto` for `impls::Pluto`, `pluto,smol` or `pluto,tokio` for native
`impls::AsyncPluto`, or just `pluto` for WebUSB. Driver aliases are `pluto`,
`plutosdr`, and `adalm-pluto`. `serial` preserves its exact USB spelling and
leading zeros; `index` takes precedence when both are present.

```sh
cargo run --no-default-features --features pluto --example probe -- --args driver=pluto
# Explicit hardware test, including native async when smol is enabled:
cargo test --no-default-features --features pluto,smol --test pluto_hardware -- --ignored --nocapture
```

`Registry` and `AsyncRegistry` can probe and open the device. `info()` includes
USB identity, reported board/firmware, IIO context metadata, and an `iio_devices`
JSON array. Typed backends expose the complete cached XML model through
`context()`.

One RX channel provides frequency, sample rate, RF bandwidth, gain, AGC,
antenna/port, and automatic DC offset controls. The sample-rate range covers the
FIR profiles managed by the driver; other numeric ranges come from firmware.
RF and baseband DC tracking are enabled on open when supported; use
`channel.dc_offset().disable()` or `.enable()` to change this (await on async devices).
Setting sample rate loads the matching AD936x FIR profile and also sets analog
bandwidth to the nearest supported value to its actual readback; an explicit
bandwidth set afterwards takes precedence. Setting gain selects manual mode;
enabling Seify AGC selects slow attack. The standalone Pluto driver also exposes
fast-attack/hybrid modes. The Seify gain element is `RX`, and the frequency
component is `RF`. Port names are internal AD936x inputs; Pluto has one physical
RX connector. TX and timed activation are unsupported.

```rust,ignore
let device = seify::Device::<seify::impls::Pluto>::from_args("driver=pluto")?;
let channel = device.rx(0)?;
channel.frequency().set(2_450_000_000.0)?;
channel.sample_rate().set(2_500_000.0)?;
channel.bandwidth().set(2_000_000.0)?;
channel.gain().set(30.0)?;
let mut rx = device.rx_streamer(&[0])?;
rx.activate()?;
```

Run `cargo run --no-default-features --features pluto --example rx_generic -- --args driver=pluto` for a
complete capture example. Async channel creation and controls use `.await`.
`rx_streamer_with_args` accepts `buffer_samples` (default 65,536 complex frames).
The RX stream returns normalized `Complex32`, retains block tails across short
reads, and uses a separate USB pipe from controls. Negative read timeouts use the
driver's default three seconds; zero returns cached samples or Timeout. A failed
or cancelled exchange requires deactivation before reactivation. No FIR loading,
resampling, timestamps, or reliable sample-loss reporting is implemented.

Clones share one control session. Stream handles own their RX pipe and may
outlive device handles. Drop all streams before calling
`device.as_inner().shutdown()` (await it for `AsyncPluto`); otherwise it returns
Busy, including for stopped stream handles. Successful shutdown releases the
shared control session while keeping cached metadata readable. Stop RX before
retuning if samples from the previous configuration must be discarded.
Browser cleanup is asynchronous; explicit deactivation is preferred.

## WebUSB

HackRF, HydraSDR, bladeRF 1, PlutoSDR, RTL-SDR, and UHD are available on
`wasm32-unknown-unknown`. Only `AsyncHackRf`, `AsyncHydraSdr`, `AsyncBladeRf`,
`AsyncPluto`, `AsyncRtlSdr`, `AsyncUhd`, `AsyncRegistry`, and the async
device/streamer APIs are connected to those drivers on wasm; their synchronous
backends remain native-only.

Build it with:

```bash
cargo check --target wasm32-unknown-unknown --no-default-features --features hackrf,hydrasdr,bladerf1,pluto,rtlsdr,uhd
```

WebUSB's `web-sys` bindings require `--cfg=web_sys_unstable_apis`; this
repository supplies it for `wasm32-unknown-unknown` in `.cargo/config.toml`.
Applications consuming Seify as a dependency must add the same target setting
to their own Cargo configuration. A browser only probes devices already
authorized for the page. Call `AsyncRegistry::request_permission` from a browser
user gesture, then probe or open the authorized device in the window or a Web
Worker. Without a `driver` argument, the chooser includes devices supported by
all registered WebUSB backends. Opening itself never displays the chooser.

A framework-free, driver-agnostic browser example with discovered receiver
controls and a finite-capture magnitude plot lives in `examples/webusb`. Run it
with:

```bash
cd examples/webusb
trunk serve --open
```

The HackRF backend exposes RX channel 0, the single `ANT` port, 1 MHz–6 GHz
tuning, 2–20 Msample/s rates, and physical `AMP`, `LNA`, and `VGA` gain elements.
Its baseband-filter bandwidth follows the selected sample rate and is not a
separate Seify capability.

The RTL-SDR backend supports R820T-family and R828D tuners through `rtlsdr-nusb`.
Use `rtlsdr,smol` or `rtlsdr,tokio` for native async operation. It exposes RX
channel 0, the `RX` antenna, automatic/manual `TUNER` gain in dB (0–52.5), and
900,001–3,200,000 samples/s. Tuning spans 28.8 MHz–1.766 GHz; Blog V4 devices
also expose HF tuning. The driver reports quantized frequency/sample rates,
and reads return converted complex samples with partial-read and timeout support.
Standalone bandwidth control and other tuner families are not supported by this
driver. `index` takes precedence over `serial`; serials retain their USB spelling
and leading zeros.

The `uhd` backend uses [uhd-rs](https://github.com/bastibl/uhd-rs) without C++
UHD or system USB libraries. Enable `uhd` for synchronous `impls::Uhd`, or
`uhd,smol` / `uhd,tokio` for native `impls::AsyncUhd`. WebUSB needs only `uhd`.
Firmware and FPGA images are embedded by default. The optional dependency is
GPL-3.0-or-later; see its license for alternative licensing terms.

Radio support covers B200 (including revisions before 5), B210, B200mini,
and B205mini. It exposes RX channel 0 with selectable `RX2` / `TX/RX` receive
connectors, 70 MHz–6 GHz tuning, and manual `PGA` gain of 0–76 dB in 1 dB steps
or AGC. Rates from 429.6875 S/s through 61.44 MS/s use automatic clock selection.
Stop the stream before changing a rate that requires a different master clock.
Rate and frequency getters return actual quantized values. Frequency arguments
accept `lo_offset` or SoapyUHD's `OFFSET` in Hz; the offset must fit within half
of the selected master clock.

`channel.bandwidth().set(hz)` controls the analog receive filters from 200 kHz
through 56 MHz, limited by the master clock. Manual requests persist across rate
changes; setting zero restores automatic bandwidth. `channel.dc_offset().enable()`
and `.disable()` control automatic baseband DC correction. Bandwidth, antenna,
and DC correction getters query the driver, including after clock changes.
TX, timed streaming, and the second B210 channel are not yet exposed.
B210 channel 0 is the A-side receiver. Opened-device metadata includes the
motherboard `model` and `revision`, even when its USB descriptor says B200.

The backend uses the published `uhd-rs` 0.1.4 release from crates.io.

Select with `driver=uhd,serial=...` (serials preserve leading zeros), or `index=N`
which takes precedence. A stream must be activated before reading. Reads may
be partial and return `Error::Timeout` when no samples arrive; a negative timeout
waits indefinitely. The RX MTU is 4086 samples per packet; larger buffers let a
read combine already completed packets without waiting to fill the buffer.
Only one stream can be claimed at a time. Typed streams expose
`close()` and typed backends expose `shutdown()` for explicit cleanup. In a
browser, restart a stopped stream to reuse it; after closing a stream that
submitted transfers, shut down and reopen the device before claiming another.
Firmware re-enumeration may require another user gesture for WebUSB permission.
`Error::requires_usb_permission()` identifies this recoverable setup step.

```bash
cargo run --no-default-features --features uhd --example probe -- --args driver=uhd
cargo run --no-default-features --features uhd --example rx_generic -- --args driver=uhd
```

Use the generic API with an argument string to select a backend at runtime:

```bash
cargo run --no-default-features --features rtlsdr --example probe -- --args driver=rtlsdr
cargo run --no-default-features --features rtlsdr --example rx_generic -- --args driver=rtlsdr
```

Additional driver-specific arguments can be passed in the same string:

```bash
cargo run --no-default-features --features soapy --example probe -- --args driver=soapy,soapy_driver=rtlsdr
```

## Example

```rust
use num_complex::Complex32;
use seify::DynDevice;

pub fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dev = DynDevice::new()?;
    let rx0 = dev.rx(0)?;
    let mut samps = [Complex32::new(0.0, 0.0); 1024];
    let mut rx = rx0.streamer()?;
    rx.activate()?;
    let n = rx.read(&mut [&mut samps], 200000)?;
    println!("read {n} samples");

    Ok(())
}
```
