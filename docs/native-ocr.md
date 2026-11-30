# Native OCR runtime

`proctoring-analysis-runtime::ocr` defines a pluggable native OCR boundary and
an optional Tesseract CLI backend. The backend accepts encoded PNG/JPEG/PPM frames,
checks image size and dimensions, permits only `eng`, `rus`, and `bel`, runs one
OCR process at a time, bounds TSV output to 1 MiB, and kills a process that
exceeds 15 seconds. It returns bounded word text and boxes with the Tesseract
version and an aggregate SHA-256 derived from the selected traineddata hashes.

No OCR executable or language data is bundled or published. A branded desktop
package may enable this backend only after selecting an approved native
Tesseract build and language-data set, checking each redistribution license,
and pinning the artifacts. At runtime, `TESSERACT_PATH` selects the executable
and `TESSDATA_PREFIX` may select the traineddata directory; absent or
unsupported runtime/model data yields an explicit `unavailable` capability and
result. Invalid images, process errors, or timeouts yield `failed`; capped
results are marked `partial`.

The Linux Wayland and Windows recorders sample display frames at most once per
source every ten seconds. Linux uses one pending frame; Windows uses one
pending slot per canonical display and one dedicated worker that runs inference
serially. A burst from four displays can therefore queue all four samples. The
Windows bound is four pending samples plus one active sample. Each downsampled
BGRA/RGBA buffer is at most 2.1 megapixels and 16 MiB (at most 8.4 MB / 8.01
MiB at four bytes per pixel), so sample pixel buffers total at most 42 MB / 40.1 MiB,
excluding one active PPM conversion buffer of at most 6.3 MB. Capture does not
wait for inference. An accepted sample is copied on the recording worker
before nonblocking enqueue. Windows frames above 2.1 megapixels are
nearest-neighbor downsampled before copying, so 4K displays remain eligible.
Linux accepts RGB, BGR, RGBA, and BGRA frames up to 2.1 megapixels; Windows
normalizes native `Rgba8`/`Bgra8` capture formats and preserves channel order.
The analysis worker converts samples to PPM and appends `analysis.ocr` events
to the local session journal.
The event's `occurred_at_ms` matches the recording timeline; `capturedAtMs` is
wall-clock capture time, and `timelineOffsetNs` records the monotonic media
position for synchronized playback. If Tesseract or selected language data is
missing, sampled frames produce explicit `unavailable` results. Invalid frame
data and runtime errors produce `failed` results. Queue overload produces a
separate `analysis.ocr_overload` event with the per-source dropped count and
latest dropped wall-clock/time-offset pair. OCR events include source, capture
offset, bounding boxes, state, and runtime/model provenance. Linux shutdown
joins at most one outstanding OCR job; Windows drains its bounded queue of up
to four pending jobs plus one active job before finalization. Each inference
has a 15-second deadline; first-use runtime discovery can run two commands with
separate two-second deadlines and hashes up to 256 MiB per selected language
file. Local filesystem and journal-lock time are also part of shutdown latency,
so neither 15 seconds nor five times that interval is a hard stop-time bound.

Image bytes stay in native code and are never passed through Tauri IPC. OCR
output is sampled extracted screen text with word boxes; it is not exhaustive
screen coverage, a detector conclusion, transcription, or misconduct finding.
This interface and its unit tests do not establish model accuracy, language
quality, privacy suitability, or packaged-platform availability. macOS
ScreenCaptureKit now samples each selected display every ten seconds and
downscales before copying into native memory. Native and Rust queues each hold
one sample per display, up to four displays; this avoids one busy display
starving the others. Each sample is at most 2.1 megapixels / 8.4 MB (8.01
MiB). Each four-slot queue retains at most 33.6 MB (32.1 MiB). Including both
queues, one active raw/PPM sample and the peak temporary FFI transfer, macOS
OCR pixel payload is conservatively bounded to about 91 MB (87 MiB), excluding
capture framework source buffers and queue metadata. If native frame metadata
or the FFI queue fails, the client records an `analysis.ocr` failed result for
the associated source when available, or `display:unknown` when the native
queue cannot identify one. Journal serialization, lock, and append failures
are retained in a bounded worker error list and logged during shutdown without
including participant or media data. Windows integration has not been built
or qualified on a Windows host, and neither platform integration establishes
screen-text accuracy or suitability for consequential decisions.
