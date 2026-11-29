# Matroska views worker

This comparison binary reads Matroska through the library's public API and
emits the track extension, block addition, CodecState, attachment and
segment metadata views used by the comparison harness. The binary is
built as `matroska-views-worker`. Its comparisons exercise the source
facts and the explicit compatibility projections.

Inputs with Tracks and no Clusters expose their tracks and documents.
Packet side-data views follow additions to the track configuration.
