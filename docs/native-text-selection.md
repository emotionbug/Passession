# Native text selection

Selection belongs to the Rust content owner. Chat uses source-indexed text runs in `packages/gui/src/features/timeline/chat_row.rs` and `markdown/`; files use `features/files/markdown.rs` and `editor/{buffer,view,field}.rs`; execution logs use `features/logs/view.rs`. See [Markdown rendering](markdown-renderer.md).

Selection must remain usable while scrolling, changing pane width and opening/closing supporting views. A selection gesture must not submit a prompt, activate a link unintentionally, or switch sessions. Preserve source text exactly for copying, including code whitespace and literal file paths.

Keep selection offsets in source text, not in a previous frame's glyph rectangles. Chat paints selection after the current row layout so resizing follows reflow; the source editor keeps buffer selection separate from cached visible-row geometry. Preserve code whitespace and Unicode boundaries when mapping hits to source and copying. Scrolling a code block or detail body must not also scroll the outer timeline.

The source editor shifts later line offsets after an edit and remeasures width
and wrap only for changed lines. A change in wrap columns or font size rebuilds
line geometry. Long unwrapped lines are laid out around the viewport or the
requested caret. Horizontal scrolling must not restart tab stops or split a
grapheme. File Find and syntax highlighting share immutable buffer revisions.
A late result cannot move the selection in more recent text or color a reopened
file. Find navigation and replacement use the same original UTF-8 boundaries.

The composer, chat, Markdown preview, source editor, single-line fields, Git
diffs, PR comments, terminal and logs share Makepad's `TextSelectionController`.
Drag to select characters, double-click
and drag to select whole words, or triple-click and drag by logical paragraph
(source line in the editor). Reversing direction retains the entire starting
word or paragraph. A wrapped visual line is not a paragraph boundary.

Touch movement before a long press pans the surface. After a long press, small
finger movements do not disturb the word selection. Moving to an edge continues
scrolling with the pointer held still, up to the scroll limit. A single-line
field scrolls horizontally; wrapped editors scroll vertically.

Desktop editing follows Windows conventions, including on narrow windows.
In chat, Enter sends and Shift+Enter inserts a line break. Android and iOS
insert a line break on Enter and use the send button to submit.

| Action | Windows, Linux and macOS | Additional macOS keys |
| --- | --- | --- |
| Word movement / selection | Ctrl+Left/Right, with Shift to extend | Option+Left/Right, with Shift to extend |
| Line start / end | Home / End | Command+Left/Right |
| Document start / end | Ctrl+Home/End | Command+Up/Down |
| Word deletion | Ctrl+Backspace/Delete | Option+Backspace/Delete |
| Line deletion | — | Command+Backspace/Delete |
| Undo / redo | Ctrl+Z / Ctrl+Y or Ctrl+Shift+Z | Command+Z / Command+Shift+Z |

Right-click a selection to keep it and choose an available edit command.
Clicking inside selected editable text places the caret on release. Dragging
it to a new position moves the selection; hold Ctrl (or Command on macOS)
when releasing to copy. Undo reverses the whole drop. A drop inside the
original range leaves it alone. Passwords, read-only text and in-progress
IME compositions cannot be moved this way. Selecting PR text does not
overwrite the clipboard; choose Copy explicitly.

Line movement follows visual rows in wrapped inputs and logical lines in the source
editor. Leave AltGr, mixed modifiers and unimplemented paragraph shortcuts to their
OS/IME owner. Composition, read-only/password restrictions and existing undo groups
still apply; autocomplete accepts only unmodified arrows.

Wrapped inputs never scroll horizontally. A soft wrap can leave trailing spaces
beyond the viewport's measured advance width; revealing a caret in that whitespace
must not shift every row left and clip its leading glyph. Keep the original source
and selection geometry instead of deleting spaces or adding compensating padding.

Android uses the system floating text-action toolbar (`ActionMode.TYPE_FLOATING`), not automatic copy on release. Editable fields expose Paste when the clipboard contains text, Select All, and Copy/Cut only when their capabilities permit them; read-only content exposes Copy and Select All. Password fields do not expose their contents through Copy/Cut. The Rust owner performs each selected action through its existing editing/undo model. JNI clipboard and editor strings preserve UTF-16, including Hangul and supplementary characters.

The shared selection registry fences native actions by owner and request token. A pointer down outside the owner clears the previous selection and toolbar before dispatching that same pointer event normally; it must still activate the clicked control. Focus loss, owner disposal, source replacement and app deactivation also invalidate stale actions. A held text drag retains selection ownership instead of starting parent scrolling.

Toolbar anchors come from the painted caret/selection area and are resolved after parent layout, alignment and clipping finish. An early draw-time zero-size clip must not destroy a valid request. Reflow, scrolling and keyboard resizing update the visible anchor; offscreen selections do not leave a floating toolbar at stale coordinates.

`TextSelectionHandles` is the common touch renderer for insertion and range
handles. Platform `event/text_handle.rs` owns hit testing, touch capture, fixed
endpoint identity, slop, frame timing, edge-scroll deltas and magnifier lifetime.
Owners only map current coordinates to their source/terminal positions, apply
their bounded scrolling and update their existing selection/edit model. Do not
add per-screen handle physics or Android editor overlays.

Handle touches are routed before ordinary touch dispatch, including when the
knob extends outside the text owner. Parent scrolling cannot steal the drag.
On Android and iOS a range handle stops before collapsing or crossing the opposite
endpoint. Where crossing is allowed, the grabbed endpoint stays fixed. Frame events
continue edge selection while the finger is stationary; release, cancellation,
owner replacement and focus loss stop it. A completed drag restores the native
action toolbar; cancellation does not open one.

Android API 28+ supplies the magnifier. iOS uses the system text loupe when
available and a horizontal edit menu above or below the selection. Older
versions retain handles without magnification. IME and ActionMode remain OS integrations,
while selection, source offsets and undo remain Rust-owned. Password capability
restrictions remain unchanged.

Rust-only owners explicitly import
`makepad_widgets::text_selection_handles::DrawTextSelectionHandle` into a reachable
Live document before lazy construction. Wildcard Live imports prune unused
identifiers and are not sufficient to initialize this shader.

Touch-down in an editable field only starts a pending gesture. Focus, caret
placement and keyboard presentation require an uncancelled tap released inside
the same field. A pan, leaving the field, cancellation or owner/model/geometry
change invalidates it even if the pointer later returns. Long press owns text
selection separately; mouse and explicit programmatic focus remain immediate.
This contract applies to common TextInput and the manually routed file fields.

The hold threshold opens the Android menu before finger-up. Stationary move
events must not collapse the selected word merely because keyboard appearance
moves its field. Closing or declining a native toolbar does not blur the input.
Manually drawn file panels publish their current focus area before children
publish action requests; parent alignment/clipping still resolves afterward.

Glyph atlas overflow must not invalidate existing painted coordinates or omit
the next character. Text uses stable texture pages, with page-specific draw
batches and a complete hit area across pages. Overlay backgrounds, text and
icons share a distinct draw-call group; long runs do not accumulate depth past
later layers.

Test pointer and touch selection, cross-block ranges within a message, code copy, links, text scaling, keyboard visibility and resizing on the actual platform. Chat selection is row-owned; do not imply one selection spans arbitrary virtualized messages. Linux screenshots do not establish Android/iOS selection behavior or mobile source editing; record those boundaries separately. Embedded browser/DOM selection and executable React renderers are outside the native product scope.
