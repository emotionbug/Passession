# Markdown rendering

Markdown is parsed with `pulldown-cmark` and painted by Rust/Makepad code. Chat owns `packages/gui/src/features/timeline/markdown/{model,worker,view,html}.rs` and `chat_row.rs`; file preview owns `features/files/markdown.rs`. Syntax highlighting is shared through `psess-highlight`, with feature-owned workers and layout.

Keep source text separate from its rendering. Streaming a message must not rewrite durable history or lose the association between a displayed block and its source message. Markdown file preview and source editing use the same host-side file identity, not a second local copy with independent save behavior.

Links must retain their context: relative file links resolve against the document/session location on the selected host, while external URLs open outside the application. Equal path strings on different hosts are not the same file. Do not introduce a webview to render links or execute embedded HTML/scripts.

Use native theme/text styles and preserve copy/selection, code formatting, lists, tables and long-content scrolling. Chat keeps stable row identity and source-indexed selection while its `PortalList` virtualizes rows. File preview shares the editing session's remote content; switching presentation must not create a second save owner. Keep error states visible for failed file/image acquisition. Do not fabricate a successful preview for unsupported content.

Chat images fit the available width × 320 px at display scale. A larger box requests sharper pixels while the current image stays visible. The lightbox, avatars and zoomable file view keep full quality up to 4096 px per side. Files Markdown loads visible images only, up to 2048 px wide and 4096 px tall, and keeps their layout when pixels are evicted. Chat and Files each cache up to 100 MiB of decoded pixels, least recently used first (500 chat acquisitions; 1000 Files entries shared by local and web images and icons). Both share two native decode workers and a 256 MiB budget for outstanding inputs and output pixels. Images over 32 MiB before rasterization, or rasters over 16,384 px per side or 128 MiB in native or RGBA pixels, are rejected even for a thumbnail. Chat starts at most four acquisitions at once; work that cannot fit waits for capacity.

Tap a chat image or tool preview to open the viewer. Pinch to zoom up to 8×, then drag with one finger to pan. Double-tap a detail to zoom in or double-tap again to fit the image. Images wrapped in a Markdown link still open the link.

A completed **Read** shows an image from the session host, even after reopening a conversation with no saved pixels. Folded tool groups show each file once. Hover for a larger preview, expand the call to see the image with the returned text, or tap the image to zoom. These views use the original file rather than the model's smaller copy. SVG drawings render at the requested size, up to the same 4096 px limit.

The first preview reads the file as it is on the host then. While cached, zoom uses those same bytes even if the file changes. The original shares the chat image budget with the decoded pixels. If the file is missing or unreadable, Read shows the saved image when available. A read of a Git revision never substitutes the working tree's file.

**Eval** previews the returned images below the tool name. Expand the call to read the text and see each image in output order. Tap a preview to enlarge it. If a saved image is no longer available, its place is marked and the other results stay visible. Copying the details inserts an image label instead of the encoded bytes.

## Streaming work

Assistant messages and reasoning share a grapheme-safe reveal clock. First
sight shows the text whole. A growing tail starts on its first frame and drains
at the peak backlog of the current burst per 100 ms, without slowing as the
backlog shrinks. This bounds animation delay, not parsing or layout time.
Large Markdown tails that already need background preparation skip intermediate
animation steps. A later row, a wait for background work or the end of the
turn releases earlier text immediately. Text that arrived while the
conversation was off screen (hidden tab or pane, app in the background) is
released whole when it is shown again. Short completed messages can use the
same inline parser and layout as small live updates. Historical rows share a
16 KiB parse allowance, a 16 KiB layout allowance, and a soft 4 ms deadline
per draw, so opening a full screen of replies doesn't block on shaping them
all. Rows outside that budget use the worker. For live text, preparation
admits at most 16 KiB of inline layout text per pass, with a soft 4 ms deadline
checked between layout calls. Multiple ready paragraphs can therefore publish
in the current frame instead of requiring a worker round trip for every reveal.
This is an admission limit, not a hard frame-time guarantee: one font
initialization or shaping operation can exceed the deadline.

Larger documents and work exceeding the inline layout allowance retain the
staged whole-document pipeline, including an open paragraph with no safe
Markdown split:

1. `MarkdownWorker` retains the immutable timeline entry and copies at most
   64 KiB per preparation pass. Two parser workers share a 64-request queue.
   Normalization, Markdown parsing, semantic flattening, find ranges and
   grapheme-boundary walks for larger documents run there, not during UI paint.
2. One captured revision finishes even while newer tokens arrive. The latest
   demand replaces intermediate demands; it cannot continuously cancel the
   revision being prepared. Canonical timeline events are never coalesced here.
3. `MarkdownPresentation` retains the published document while preparing its
   successor. A preparation pass advances the document's unprepared paragraphs
   in order until the same soft 4 ms deadline, checked between paragraphs, and
   always at least one: font-span mapping (at most 256 segments of a paragraph
   per pass), then non-blocking `AsyncLayout` admission and hydration. A
   long message resumes at its first unfinished block instead of spending
   each frame's allowance revisiting completed sections. The final pass
   measures the whole document. Never limit a pass to one paragraph: a
   long message then stays blank for two frames per paragraph, list item and
   table cell, at whatever rate the platform delivers frames. `AsyncLayout` shapes
   and wraps the complete immutable text with a worker-local font
   loader/shaper and shared immutable font bytes. Inline and worker layout use
   identical options. Arbitrary byte/word splitting is not used to approximate
   Unicode shaping.
4. UI hydration admits at most 4096 glyphs and 128 rows per paragraph and pass.
   Source, styles, find results, links, copy ranges and all paragraph/code/table
   layouts publish together. Width, typography, appearance and find occurrence
   are part of presentation identity; a recycled row cannot inherit an older
   owner's result. Pointer-keyed paragraph indexes retain their immutable owner.

The layout service has one CPU worker per font service, at most 64 waiting jobs,
and latest-waiting replacement per owner. Full queues retain unadmitted demand
and retry without blocking. Final UI layout disposal is also deferred, including
when the last external selection run releases it. The app owns the initial
signal and 1/60-second timer continuation, draining 4096 glyphs/128 rows per
batch even when no row/window is drawing. Signals cannot bypass that cadence.
Font-face initialization and allocation are not claimed to have a strict
wall-clock bound.

A new revision of a streaming message reuses the parsed blocks and laid-out
paragraphs of its stable prefix: blocks that end before the last block
boundary that later text cannot change. Only the tail is captured, parsed and
laid out again. A revision that is not an append of the previous source
(checked once per revision), link reference definitions or raw HTML can require
whole-document preparation. An open top-level code fence can resume after a
complete line. It remains one block for copy, highlighting and search; a
partial closing fence or CRLF must still parse like a full document.

Row presentation (parsed snapshot, paragraph layouts, fence highlights) is
disposable and kept for at most 128 rows plus the visible set, least recently
shown first out. Interaction state (measured height, expansion, selection
anchors) is kept separately, so an evicted row re-prepares on return without
moving the scroll position.

Chat fences and read/write source previews preserve their shared highlighting
worker and existing 100,000-byte syntax-color limit. On native clients,
independent code blocks can be parsed without a UI round trip between them.
Tool previews retain their plain-text pending behavior. An assistant
candidate waits for available syntax
colors or the existing unsupported/over-limit plain-text result before publication;
the prior complete assistant snapshot remains selectable meanwhile.

`PortalList`'s opt-in measurement pass determines exact heights and final row
positions before painting. Only then is the viewport supplied to `ChatKit` and
`Canvas`. Never substitute preliminary upward/sticky-row positions or stale
geometry for this contract. Within a long assistant message, scrolling revisits
the visible blocks, including visible rows of long lists and tables. Count
overhanging glyphs as visible even outside their line's advance. Row and glyph
indexes then cull text, including giant unwrapped code lines, before rasterization.

Measuring an image may use its known dimensions but must not fetch, decode
or keep its pixels hot. Visible images request pixels at the current scale.
Only documents that use a changed image need to revisit its layout.

Keep the whole published message available for selection, copy and Find. A
match outside the viewport must still supply its scroll destination. Reuse
positions only while the source and layout agree: a disclosure, a newly loaded
image or even same-height image fallback text can change later offsets. A
streaming revision can keep its unchanged prefix, never the superseded tail.

`Canvas` retains layout runs and separators without joining the text on paint.
Drag hits respect nested clips and source order even in overlapping columns.
Spatial and prefix-hash indexes are built on demand; explicit copy materializes
only the selected source range. Code-copy hits share a `Substr`.

Unchanged chat rows reuse their measured height and retained drawing. Scrolling
and reflow still repaint at the final position: translating old glyphs would
also retain old clipping and hit geometry. Give asynchronous work the row's own
draw list during dry measurement, before it has an area; invalidating a parent
does not invalidate retained children. Returning from a hidden timeline must
invalidate its rows even when their source is unchanged, because a completion's
redraw request may have been consumed while hidden. Timed feedback and native
selection/input registration must stay active until they settle.

The assistant pipeline no longer uses the previous desktop presentation cap.
Full source reaches the parser and layout path; no new truncation was added.
Synchronous Markdown entry points remain for other feature surfaces. Parsing,
initial measurement and indexing still scale with document content. Repaint
cost depends on the visible structure, including overlapping glyphs.

## Verification

Exercise chat and file preview with streaming text, code, lists, tables, links, selection/copy and a large document. Verify edit/save/read-back and failure recovery separately from preview. Keyboard, pointer and touch selection have different native behavior and must be tested on the affected platform.

Record Rust rendering evidence separately from the historical Flutter screenshots in [testing](testing.md). Neither Linux rendering nor a parser test proves Android/iOS selection, device image acquisition or every Markdown edge case. See [native text selection](native-text-selection.md).

The staged pipeline, Unicode/layout boundary cases, queue saturation, retained
source selection and final-position geometry have regression test source.
Those additions were not executed during the static-only implementation request;
they are not runtime or performance evidence.

An isolated smoke using the production parser, worker and reveal code exercised
incremental short Hangul/ZWJ updates, final publication, a 198,003-byte worker
handoff retaining the prior snapshot, and owner replacement. It does not prove
native frame cadence, layout latency or Android interaction; no GUI build or
device scenario was run for the inline-reveal change.
