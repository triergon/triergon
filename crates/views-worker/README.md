# views-worker

The harness builds two comparison binaries from this package. `codec-views-worker`,
enabled with `views`, reports codec, framing, reader and picture properties.
`play-views-worker`, enabled with `play`, reports facade probes, seeks and raw playback
output. The binaries preserve their individual command lines and trace formats.

Direct commands that load a whole file apply the same 256 MiB input bound as
table commands. Numeric traces use one row per record. When the operation reports
a library refusal with details, the kind 8 row folds the diagnostic and shows its
bytes in hexadecimal after the numeric fields.
