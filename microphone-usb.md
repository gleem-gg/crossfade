# USB control protocols of Blue Yeti and Elgato Wave microphones

What is known about settings beyond standard USB audio volumes, collected in
December 2026. Neither vendor publishes these protocols: everything here comes
from community reverse engineering (see [Sources](#sources)) and from the USB
descriptors of a Yeti (`046d:0ab7`) and a Wave XLR (`0fd9:007d`).

Only the Yeti X and Yeti GX are controlled over HID. Crossfade implements the
Wave XLR's settings (`src/wave/xlr.rs`); the rest is reference.

## Blue / Logitech

| Model | USB ID | HID interface | Settings |
|---|---|---|---|
| Yeti (Logitech) | `046d:0ab7` | input only: consumer and telephony keys | ALSA |
| Yeti (original) | `b58e:9e84` | consumer keys; C-Media reports that can rewrite the EEPROM | ALSA |
| Yeti Nano | `b58e:0005`, `046d:0ab1` | no HID++ on `0005`; `0ab1` unknown | ALSA |
| Yeti X | `046d:0aaf` | HID++ 2.0, usage page `0xFF43` | HID++ |
| Yeti GX | `046d:0afc` | HID++ 2.0, usage page `0xFF43` | HID++ |

- The classic Yeti's HID interface has no output or feature reports, so its
  polar pattern can't be set. The feature report layout in blueyeti-linux's
  README is unverified and can't apply to `0ab7`.
- The mute button of `0ab7` can be neither read nor set: pressing it changes no
  mixer element and sends no HID report. It mutes before the USB audio chip,
  leaving a faint noise. The chip's own mute ("Mic Capture Switch") gives
  digital silence and doesn't change the button's light.
- `0ab7` has a Realtek extension unit (`0x19`) in its capture path. On firmware
  0.20 a request to it resets the microphone (blue-yeti-autoreset). Leave it
  and ALSA's "Extension Unit Switch" alone.
- Never send the original Yeti's C-Media reports: they reach the EEPROM that
  holds its USB identity.
- No usable data was found for the Yeti Orb, Yeti Pro and Snowball.

### HID++ (Yeti X, Yeti GX)

Short request `10 ff <index> <function << 4 | software id> <3 bytes>`, long
reply `11 ff <index> …`. Look the feature index up at runtime
(`10 ff 00 0<sw> <id hi> <id lo> 00`, index in reply byte 4). Payload bytes:

| Feature | Yeti X | Yeti GX |
|---|---|---|
| `0x8370` read | fn2 `[0, field]`, value in payload byte 3; field 0 mute, 1 gain | same; field 2 Smart Audio Lock |
| `0x8370` gain | fn3 `[0, 2, 0–100]` | fn3 `[0, 1, 0–100]` |
| `0x8370` mute | fn3 `[0, 0, v]`, **1 = muted** | fn3 `[0, 0, v]`, **0 = muted** |
| `0x8370` Smart Audio Lock | – | fn3 `[0, 5, 6]` off, `[0, 5, 7]` on |
| `0x8330` pattern | fn1 reads, fn2 `[p]` sets: 1 stereo, 2 cardioid, 3 bidirectional, 4 omni | – |
| `0x8360` headphones | fn2 `[0, 0]` reads, fn3 `[0, 2, 0–100]` sets | – |
| `0x8350` blend | fn2 `[0]` reads, fn2 `[1, 0, v]` sets (0 microphone, 100 computer) | – |

- The Yeti X sends nothing when its knobs move; the GX notifies.
- On the Yeti X, `0x8350` fn2 `[1]` without a value sets the blend to 0.
- Access needs a udev rule: `hidraw` nodes can be root-only.

## Elgato Wave

| Model | USB ID | Protocol |
|---|---|---|
| Wave:1, Wave:3 | `0fd9:006e`, `0070` | A, 16-byte block |
| Wave XLR | `0fd9:007d` | A, 34-byte block |
| XLR Dock | `0fd9:00a6` | A, 34 or 64 bytes (sources differ) |
| Wave Neo | `0fd9:0098` | A at `wIndex 0x3300`, device recipient (`A0`/`20`), 19 bytes |
| Wave XLR MK.2 | `0fd9:00b6` | B, bank `0x0203` |
| XLR Dock MK.2 | `0fd9:00c7` | B, bank `0x0103` or `0x0203`, depending on firmware |
| Wave:3 MK.2 | `0fd9:00ca` | B, bank `0x0103` |
| Wave XLR Pro | `0fd9:00b4` | B, bank `0x0103`, larger blocks |

### Protocol A

Class requests: read `bmRequestType 0xA1, bRequest 0x85`, write `0x21, 0x05`,
`wValue 0`, `wIndex 0x3303`. Interface 3 has no kernel driver, so claiming it
leaves audio running. Read the whole block, change the bytes, write it all back.
Values are little-endian; levels are 1/256 dB, mixes 1/256 percent.

| Field | Wave XLR | Wave:1 / Wave:3 |
|---|---|---|
| Gain | 0–1 | 0–1 |
| Mute | 4 | 4 |
| Clipguard | 5 | 5 |
| 48V phantom power | 6 | – |
| Low cut | – | 6 |
| Headphone volume | 9–10 | 7–8 |
| Headphone mute | – | 9 |
| Mic share of the headphone mix | 12–13 | 10–11 |
| Dial mode (1 gain, 2 headphones, 3 mix) | 14 | 12 |
| Gain lock | 28 (stored, not enforced) | 15 |
| Low impedance | 33 | – |

The layout depends on the API version, bytes 0–1 (major, minor) of block
`wValue 0x0A`. The Wave XLR column is API 1.3 to 1.6; 1.2 has 29 bytes and 1.7
is split up differently, so don't write to those. The length answered says
nothing: a Wave XLR returns as many bytes as it is asked for.

The kernel's driver sets the Wave XLR to 75 dB gain and -23.5 dB headphones
whenever it binds. PipeWire's volume only reaches the device in profiles with a
hardware mixer ("Analog Stereo"); in "Digital Stereo (IEC958)" the headphones
stay at -23.5 dB, and the LED ring with them, whatever the volume slider says.

### Protocol B

Vendor requests: read `0xC1`, write `0x41`, `bRequest 1`, `wValue` = block,
`wIndex` = bank. Block `0x0004` holds gain, mute and processing, `0x0005` the
headphones, `0x0001` the mix. Bits differ between models: in `0x0004`, byte 1
bit 1 is phantom power on the Wave XLR MK.2 but the low cut on the Wave:3 MK.2.

### Disagreements

- Wave:3 bytes 6, 10, 11 and 13–15: LibreWave #2 reads some as LED colours. The
  table follows the layout recovered from Wave Link's binary and checked on a
  device.
- Vendor requests to a Wave:3 rebooted it into DFU mode in one report and just
  stalled in another. Don't send them.
- The Wave XLR's highest gain is given as 75 or 80 dB.

## Sources

- Yeti X: [OpenLogi #786](https://github.com/AprilNEA/OpenLogi/issues/786),
  [#2726](https://github.com/AprilNEA/OpenLogi/pull/2726),
  [blue-yeti-x-linux](https://github.com/percoboats/blue-yeti-x-linux)
- Yeti GX: [yeti-gx-linux](https://github.com/hicham-bouchikhi/yeti-gx-linux),
  [yeti-gx-tray](https://github.com/sazap10/yeti-gx-tray)
- Yeti: [OpenLogi #2154](https://github.com/AprilNEA/OpenLogi/pull/2154),
  [blueyeti-linux](https://github.com/JackRozells/blueyeti-linux),
  [yeti-repair](https://github.com/come25136/yeti-repair),
  [blue-yeti-autoreset](https://github.com/lbrooney/blue-yeti-autoreset)
- Wave: [OpenXLR](https://github.com/emaspa/openxlr),
  [OpenWave](https://github.com/rikkichy/openwave),
  [wavexlr-linux](https://github.com/paulherter/wavexlr-linux),
  [Wave Link recomp](https://github.com/brandonkthomas/elgato-wave-link-linux-recomp),
  [elgato-wave3-ubuntu](https://github.com/KailasMahavarkar/elgato-wave3-ubuntu),
  [LibreWave #2](https://github.com/zhgmx/LibreWave/issues/2)
