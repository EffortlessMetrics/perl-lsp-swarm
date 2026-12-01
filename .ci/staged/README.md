# Historical qualification projections

These patches describe the former manual-only #17903 qualification design. They
are **inactive historical source rehearsals**, not the selected #19326 cutover.
The current direction retains genuine PR admission and full qualification on the
actual merge group. Passing these fixtures does not authorize removing those
events, retiring the G title producer, dispatching work, or changing protection.

`17903-root-triggers.patch` remains the one exact patch consumed by the existing
compiler-free rehearsal. Its compatibility refresh preserves the native PR title
producer and removes the retired title-dispatch call from the historical caller
projection. The tests retain dispatch failure propagation, adapter refusal,
mandatory producer metadata, root job bytes, and exact reversal.

`17903-root-triggers-combined.patch` is retained only as an older historical
artifact. It is not an automatic fallback: silently selecting a different source
generation after a patch mismatch would invalidate the rehearsal. An exact
preimage mismatch now fails explicitly.
