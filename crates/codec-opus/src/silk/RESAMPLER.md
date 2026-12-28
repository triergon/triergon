# SILK resampling to 48 kHz

RFC 6716 section 4.2.9 leaves SILK resampling to the implementation. Both decoder
policies use the same integer-ratio polyphase interpolator at 8, 12 and 16 kHz.
They select the input delay and rate-change handling described in the
[decoder README](../../README.md#behaviour-and-limits).

## Filter

The interpolator uses six, four or three output phases per input sample,
respectively. Each phase has 16 taps from a Kaiser-windowed sinc:

```text
h(t) = sinc(t) × I₀(9 × sqrt(1 - (t / 8)²)) / I₀(9)
t = tap - 7 - phase / phases
```

The coefficients use single precision with no per-phase renormalisation.
The integer phase reproduces the input sample.

## Latency and flush

The filter waits for the input under its entire span. Priming supplies
4, 8 or 11 zero input samples at 8, 12 or 16 kHz. The first 8 kHz frame
therefore emits 24 fewer output samples than its coded duration. The other
rates emit the full duration.

When SILK stops, changes rate or flushes, the held samples finish using
mirrored input, beginning with the final input sample. The hybrid decoder
adds CELT at the same output sample positions as the resampled SILK signal.
