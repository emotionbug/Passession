package dev.makepad.android;

import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.os.Handler;
import android.text.Editable;
import android.text.InputType;
import android.text.Selection;
import android.text.SpannableStringBuilder;
import android.text.Spanned;
import android.text.TextUtils;
import android.text.TextWatcher;
import android.view.KeyEvent;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.ExtractedText;
import android.view.inputmethod.ExtractedTextRequest;
import android.view.inputmethod.InputMethodManager;
import java.util.function.BooleanSupplier;

/** PSESS: a full editor, not BaseInputConnection's key-event fallback mode.
 * Android owns UTF-16 selection/composing spans; Rust owns the widget and undo.
 * Session + revision fence delayed callbacks and acknowledgements across focus.
 */
final class MakepadInputConnection extends BaseInputConnection {
    private final MakepadSurface view;
    private long session;
    private final boolean singleLine;
    private final Editable editable;
    private long revision;
    private int batchDepth;
    private boolean closed;
    private boolean dirty;
    private boolean corrected;
    private Runnable deferredCorrection;
    private final Changes changes = new Changes();
    private int sentStart, sentEnd, sentComposeStart = -1, sentComposeEnd = -1;
    private ExtractedTextRequest extractedRequest;
    private boolean extractedDuringEdit;

    MakepadInputConnection(MakepadSurface view, long session, String text, int start, int end,
                           boolean singleLine) {
        super(view, true);
        this.view = view;
        this.session = session;
        this.singleLine = singleLine;
        editable = new SpannableStringBuilder(text);
        Selection.setSelection(editable, start, end);
        editable.setSpan(changes, 0, editable.length(), Spanned.SPAN_INCLUSIVE_INCLUSIVE);
        sentStart = start;
        sentEnd = end;
    }

    // A nested batch can rewrite the same composing syllable several times,
    // or delete on both sides of a selection. Keep only the original contents
    // of the affected interval; the ending offset tracks the current Editable.
    private static final class Changes implements TextWatcher {
        private final StringBuilder original = new StringBuilder();
        private int from = -1, end;
        private boolean applying;

        @Override public void beforeTextChanged(CharSequence text, int start, int count, int after) {
            if (applying) return;
            int left = start, right = start + count;
            // A code-unit edit may split or rejoin a surrogate pair. Transfer
            // both halves so decoding the patch agrees with decoding the whole.
            if (left > 0 && Character.isHighSurrogate(text.charAt(left - 1))) left--;
            if (right < text.length() && Character.isLowSurrogate(text.charAt(right))) right++;
            if (from < 0) {
                original.append(text, left, right);
                from = left;
                end = right;
            } else {
                if (left < from) {
                    original.insert(0, text, left, from);
                    from = left;
                }
                if (right > end) {
                    original.append(text, end, right);
                    end = right;
                }
            }
            end += after - count;
        }

        @Override public void onTextChanged(CharSequence text, int start, int before, int count) {}
        @Override public void afterTextChanged(Editable text) {}

        boolean changed(CharSequence text) {
            if (from < 0) return false;
            if (end - from != original.length()) return true;
            for (int i = 0; i < original.length(); i++) {
                if (original.charAt(i) != text.charAt(from + i)) return true;
            }
            return false;
        }

        void reset() {
            from = -1;
            original.setLength(0);
        }
    }

    MakepadInputConnection reconnect() {
        publish();
        // A framework restart closes the old connection. Never hand it out again.
        MakepadInputConnection next = new MakepadInputConnection(view, session,
            editable.toString(), Selection.getSelectionStart(editable), Selection.getSelectionEnd(editable), singleLine);
        next.revision = revision;
        next.corrected = corrected;
        int start = getComposingSpanStart(editable), end = getComposingSpanEnd(editable);
        if (!closed && start >= 0 && end >= start) next.restoreComposition(start, end);
        invalidate();
        return next;
    }

    private void restoreComposition(int start, int end) {
        super.setComposingRegion(start, end);
        sentComposeStart = start;
        sentComposeEnd = end;
    }

    void flushBeforeNativeAction() {
        if (closed) return;
        finishComposingText();
        publish();
    }

    void editorInfo(EditorInfo info, boolean password, boolean numeric, boolean terminal) {
        // Terminal editors keep shell input literal: no auto-capitalization, suggestion strip or
        // autocorrect; composing input methods (Hangul) stay available.
        info.inputType = numeric
            ? InputType.TYPE_CLASS_NUMBER | (password ? InputType.TYPE_NUMBER_VARIATION_PASSWORD
                : InputType.TYPE_NUMBER_FLAG_DECIMAL)
            : InputType.TYPE_CLASS_TEXT | (password ? InputType.TYPE_TEXT_VARIATION_PASSWORD
                : terminal ? InputType.TYPE_TEXT_FLAG_MULTI_LINE | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
                : singleLine ? 0 : InputType.TYPE_TEXT_FLAG_MULTI_LINE | InputType.TYPE_TEXT_FLAG_CAP_SENTENCES);
        info.imeOptions = EditorInfo.IME_FLAG_NO_FULLSCREEN | EditorInfo.IME_FLAG_NO_EXTRACT_UI
            | (singleLine ? EditorInfo.IME_ACTION_DONE : EditorInfo.IME_ACTION_NONE);
        info.initialSelStart = Selection.getSelectionStart(editable);
        info.initialSelEnd = Selection.getSelectionEnd(editable);
        if (android.os.Build.VERSION.SDK_INT >= 30) info.setInitialSurroundingText(editable);
    }

    @Override public Handler getHandler() { return view.getHandler(); }
    @Override public Editable getEditable() { return editable; }
    @Override public boolean beginBatchEdit() {
        if (closed) return false;
        batchDepth++;
        return true;
    }
    @Override public boolean endBatchEdit() {
        if (closed || batchDepth == 0) return false;
        batchDepth--;
        if (batchDepth == 0) publish();
        return batchDepth > 0;
    }
    private boolean edit(BooleanSupplier operation) {
        if (!beginBatchEdit()) return false;
        try {
            boolean result = operation.getAsBoolean();
            dirty |= result;
            return result;
        } finally { endBatchEdit(); }
    }
    @Override public boolean setComposingText(CharSequence text, int cursor) {
        return edit(() -> super.setComposingText(text, cursor));
    }
    @Override public boolean setComposingRegion(int start, int end) {
        return edit(() -> super.setComposingRegion(start, end));
    }
    @Override public boolean commitText(CharSequence text, int cursor) {
        return edit(() -> super.commitText(text, cursor));
    }
    @Override public boolean performEditorAction(int action) {
        if (closed || !singleLine || action != EditorInfo.IME_ACTION_DONE) return false;
        // Publish even inside an IME batch: native must see the completed Hangul
        // syllable before Enter. Keep commitText as text, including multiline paste.
        flushBeforeNativeAction();
        MakepadNative.surfaceOnTextSubmit(session, revision);
        return true;
    }
    @Override public boolean finishComposingText() {
        return edit(() -> super.finishComposingText());
    }
    @Override public boolean setSelection(int start, int end) {
        return edit(() -> super.setSelection(start, end));
    }
    @Override public boolean deleteSurroundingText(int before, int after) {
        return edit(() -> super.deleteSurroundingText(before, after));
    }
    @Override public boolean deleteSurroundingTextInCodePoints(int before, int after) {
        return edit(() -> super.deleteSurroundingTextInCodePoints(before, after));
    }
    @Override public void closeConnection() {
        if (closed) return;
        finishComposingText();
        // An interrupted batch must not strand already accepted characters.
        batchDepth = 0;
        publish();
        closed = true;
    }
    void invalidate() { closed = true; }

    private InputMethodManager manager() {
        return (InputMethodManager) view.getContext().getSystemService(Context.INPUT_METHOD_SERVICE);
    }
    private void publish() {
        if (closed || (!dirty && changes.from < 0)) return;
        dirty = false;
        int start = Selection.getSelectionStart(editable), end = Selection.getSelectionEnd(editable);
        int composeStart = getComposingSpanStart(editable), composeEnd = getComposingSpanEnd(editable);
        boolean changed = changes.changed(editable);
        int from = changed ? changes.from : 0;
        int to = changed ? from + changes.original.length() : 0;
        String replacement = changed ? TextUtils.substring(editable, from, changes.end) : null;
        changes.reset();
        Runnable deferred = deferredCorrection;
        deferredCorrection = null;
        if (!changed && start == sentStart && end == sentEnd
                && composeStart == sentComposeStart && composeEnd == sentComposeEnd) {
            if (deferred != null) deferred.run();
            else if (extractedDuringEdit) updateExtractedText(0, 0, null);
            return;
        }
        sentStart = start;
        sentEnd = end;
        sentComposeStart = composeStart;
        sentComposeEnd = composeEnd;
        MakepadNative.surfaceOnTextEdit(session, ++revision, corrected, from, to, replacement,
            start, end, composeStart, composeEnd);
        corrected = false;
        manager().updateSelection(view, start, end, composeStart, composeEnd);
        updateExtractedText(from, to, replacement);
    }

    boolean hasBase(long baseRevision) {
        return revision == baseRevision && deferredCorrection == null && !changes.changed(editable);
    }

    // Native cursor moves fence old callbacks without restarting the IME.
    void synchronize(long session, int from, int to, String replacement, int start, int end) {
        this.session = session;
        revision = 0;
        corrected = false;
        applyNative(from, to, replacement, start, end);
    }

    void acknowledge(long acknowledgedRevision, int from, int to, String replacement, int start, int end) {
        if (acknowledgedRevision != revision) return;
        if (dirty || changes.from >= 0) {
            // Do not clobber an unfinished batch. If it turns out to be a
            // no-op, the correction is still valid at its outermost end.
            deferredCorrection = () -> acknowledge(acknowledgedRevision, from, to, replacement, start, end);
            return;
        }
        corrected = true;
        applyNative(from, to, replacement, start, end);
    }

    private void applyNative(int from, int to, String replacement, int start, int end) {
        dirty = false;
        changes.reset();
        removeComposingSpans(editable);
        if (replacement != null) {
            changes.applying = true;
            try { editable.replace(from, to, replacement); }
            finally { changes.applying = false; }
        }
        Selection.setSelection(editable, start, end);
        sentStart = start;
        sentEnd = end;
        sentComposeStart = sentComposeEnd = -1;
        manager().updateSelection(view, start, end, -1, -1);
        updateExtractedText(from, to, replacement);
        if (replacement != null) {
            if (android.os.Build.VERSION.SDK_INT >= 33) manager().invalidateInput(view);
            else manager().restartInput(view);
        }
    }

    private void updateExtractedText(int from, int to, String replacement) {
        if (extractedRequest == null) return;
        // A monitor opened midway through a batch already saw some of its
        // changes. Only that monitor needs a fresh base instead of the delta.
        ExtractedText update = extractedDuringEdit ? extractedText(-1, -1, editable.toString())
            : extractedText(from, to, replacement == null ? "" : replacement);
        extractedDuringEdit = false;
        manager().updateExtractedText(view, extractedRequest.token, update);
    }

    private ExtractedText extractedText(int from, int to, String text) {
        ExtractedText result = new ExtractedText();
        result.text = text;
        result.startOffset = 0;
        result.partialStartOffset = from;
        result.partialEndOffset = to;
        result.selectionStart = Selection.getSelectionStart(editable);
        result.selectionEnd = Selection.getSelectionEnd(editable);
        return result;
    }
    @Override public ExtractedText getExtractedText(ExtractedTextRequest request, int flags) {
        if (closed) return null;
        if ((flags & GET_EXTRACTED_TEXT_MONITOR) != 0) {
            extractedRequest = request;
            extractedDuringEdit = changes.from >= 0;
        }
        return extractedText(-1, -1, editable.toString());
    }
    @Override public boolean performContextMenuAction(int id) {
        if (closed) return false;
        if (id == android.R.id.selectAll) return setSelection(0, editable.length());
        ClipboardManager clipboard = (ClipboardManager) view.getContext()
            .getSystemService(Context.CLIPBOARD_SERVICE);
        int start = Math.min(Selection.getSelectionStart(editable), Selection.getSelectionEnd(editable));
        int end = Math.max(Selection.getSelectionStart(editable), Selection.getSelectionEnd(editable));
        if (id == android.R.id.copy || id == android.R.id.cut) {
            clipboard.setPrimaryClip(ClipData.newPlainText("PSESS", editable.subSequence(start, end)));
            if (id == android.R.id.cut) return edit(() -> {
                removeComposingSpans(editable);
                editable.delete(start, end);
                Selection.setSelection(editable, start);
                return true;
            });
            return true;
        }
        if (id == android.R.id.paste || id == android.R.id.pasteAsPlainText) {
            ClipData clip = clipboard.getPrimaryClip();
            return clip != null && clip.getItemCount() > 0
                && commitText(clip.getItemAt(0).coerceToText(view.getContext()), 1);
        }
        return false;
    }
    @Override public boolean sendKeyEvent(KeyEvent event) {
        if (closed) return false;
        return view.onKey(view, event.getKeyCode(), event);
    }
    // Hardware text and IME-generated delete events update the same shadow so
    // subsequent surrounding-text requests never observe stale native text.
    boolean handleTextKey(KeyEvent event) {
        if (closed) return false;
        int key = event.getKeyCode();
        if (event.isCtrlPressed() && !event.isAltPressed() && !event.isMetaPressed()) {
            int action;
            switch (key) {
                case KeyEvent.KEYCODE_A: action = android.R.id.selectAll; break;
                case KeyEvent.KEYCODE_C: action = android.R.id.copy; break;
                case KeyEvent.KEYCODE_X: action = android.R.id.cut; break;
                case KeyEvent.KEYCODE_V: action = android.R.id.paste; break;
                default: return false;
            }
            if (event.getAction() == KeyEvent.ACTION_DOWN) {
                finishComposingText();
                performContextMenuAction(action);
            }
            return true;
        }
        if (event.isCtrlPressed() || event.isAltPressed() || event.isMetaPressed()) return false;
        int character = event.getUnicodeChar();
        boolean delete = key == KeyEvent.KEYCODE_DEL || key == KeyEvent.KEYCODE_FORWARD_DEL;
        String multiple = multipleCharacters(event);
        if (!delete && (character < 32 || character == 127) && multiple == null) return false;
        if (event.getAction() == KeyEvent.ACTION_UP) return true;
        if (delete) return edit(() -> {
            removeComposingSpans(editable);
            int start = Math.min(Selection.getSelectionStart(editable), Selection.getSelectionEnd(editable));
            int end = Math.max(Selection.getSelectionStart(editable), Selection.getSelectionEnd(editable));
            if (start != end) {
                editable.delete(start, end);
                Selection.setSelection(editable, start);
                return true;
            }
            return super.deleteSurroundingTextInCodePoints(key == KeyEvent.KEYCODE_DEL ? 1 : 0,
                key == KeyEvent.KEYCODE_FORWARD_DEL ? 1 : 0);
        });
        if (multiple != null) return commitText(multiple, 1);
        if (!Character.isValidCodePoint(character)) return false;
        return edit(() -> {
            // A hardware character inserts at the caret; it is not replacement
            // text for the IME's current composing word.
            removeComposingSpans(editable);
            return super.commitText(new String(Character.toChars(character)), 1);
        });
    }
    // Committed text from IMEs that call sendKeyEvent with a character string,
    // and non-Latin hardware input (see MakepadActivity.onKey), arrives only as
    // one ACTION_MULTIPLE event whose text is in getCharacters(). API 29
    // deprecated both because the input system no longer creates such events;
    // apps on the API 24 floor still receive them.
    @SuppressWarnings("deprecation")
    private static String multipleCharacters(KeyEvent event) {
        return event.getAction() == KeyEvent.ACTION_MULTIPLE ? event.getCharacters() : null;
    }
}
