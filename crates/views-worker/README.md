# views-worker

The harness builds three comparison binaries from this package. `codec-views-worker`,
enabled with `views`, reports codec, framing, reader and picture properties.
`play-views-worker`, enabled with `play`, reports facade probes, seeks and raw playback
output. `playback-views-worker`, enabled with `playback-views`, reports the playback,
bridge and HLS layers. Each binary has its own command line and trace formats.

The library part holds what the first two share. A binary lists its views in a `Worker`;
a view reads its case from the input file and the words after it, and reports to the
`Rows` of each run, which fold every row and print it in trace mode.

Direct commands that load a whole file apply the same 256 MiB input bound as
table commands. Numeric traces use one row per record. When the operation reports
a library refusal with details, the kind 8 row folds the diagnostic and shows its
bytes in hexadecimal after the numeric fields.
