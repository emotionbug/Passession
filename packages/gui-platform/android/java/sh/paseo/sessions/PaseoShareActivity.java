package sh.paseo.sessions;

import android.app.Activity;
import android.content.ClipData;
import android.content.ContentResolver;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.res.AssetFileDescriptor;
import android.database.Cursor;
import android.graphics.BitmapFactory;
import android.net.Uri;
import android.os.Bundle;
import android.os.CancellationSignal;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.provider.OpenableColumns;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Locale;
import java.util.UUID;

/** The Android Sharesheet target. Read grants stay with this short-lived activity. */
public final class PaseoShareActivity extends Activity {
    static final String EXTRA_SHARE = "paseo.inbound.share";
    static final String EXTRA_SHARE_ERROR = "paseo.inbound.share.error";
    private static final int MAX_FILES = 8;
    private static final int MAX_TEXT_BYTES = 64 * 1024;
    private static final long MAX_FILE_BYTES = 12L * 1024 * 1024;
    private static final long MAX_BATCH_BYTES = 24L * 1024 * 1024;
    private static final long MAX_PIXELS = 32_000_000L;
    private static final int MAX_EDGE = 8192;
    private static final String STAGING = "paseo-inbound-share";
    private static final Handler MAIN = new Handler(Looper.getMainLooper());

    // Main-thread state. Only one private batch may exist, including while Rust owns it.
    private static boolean copying;
    private static boolean swept;
    private static Pending pending;
    private final CancellationSignal cancellation = new CancellationSignal();

    private static final class Pending {
        final String token = UUID.randomUUID().toString();
        final File directory;
        final String payload;

        Pending(File directory, String payload) {
            this.directory = directory;
            this.payload = payload;
        }
    }

    private static final class Rejected extends Exception {
        final String code;

        Rejected(String code) {
            this.code = code;
        }
    }

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        final Selection selection;
        try {
            selection = selection(getIntent());
            for (Uri uri : selection.uris) {
                if (checkUriPermission(uri, Process.myPid(), Process.myUid(),
                        Intent.FLAG_GRANT_READ_URI_PERMISSION) != PackageManager.PERMISSION_GRANTED) {
                    throw new Rejected("unreadable");
                }
            }
        } catch (Rejected error) {
            showError(error.code);
            return;
        } catch (RuntimeException error) {
            showError("invalid");
            return;
        }
        if (copying) {
            showError("busy");
            return;
        }
        copying = true;
        Context context = getApplicationContext();
        recoverCache(context);
        // A provider read can block; never run it on the activity or native UI thread.
        new Thread(() -> stage(context, selection), "paseo-inbound-share").start();
    }

    @Override
    protected void onDestroy() {
        cancellation.cancel();
        super.onDestroy();
    }

    private static final class Selection {
        final LinkedHashSet<Uri> uris = new LinkedHashSet<>();
        final StringBuilder text = new StringBuilder();

        void append(Object item) throws Rejected {
            if (item == null) return;
            if (!(item instanceof CharSequence)) throw new Rejected("invalid");
            String value = item.toString();
            if (value.trim().isEmpty()) return;
            if (text.length() + value.length() > MAX_TEXT_BYTES) throw new Rejected("limits");
            if (text.length() > 0) text.append('\n');
            text.append(value);
        }

        void stream(Object item) throws Rejected {
            if (!(item instanceof Uri)) throw new Rejected("invalid");
            Uri uri = (Uri) item;
            String authority = uri.getAuthority();
            if (!ContentResolver.SCHEME_CONTENT.equals(uri.getScheme())
                    || authority == null || authority.isEmpty()
                    || authority.equals("sh.paseo.sessions.files")
                    || authority.endsWith("@sh.paseo.sessions.files")) {
                throw new Rejected("invalid");
            }
            uris.add(uri);
        }
    }

    @SuppressWarnings("deprecation")
    private static Selection selection(Intent source) throws Rejected {
        boolean multiple = Intent.ACTION_SEND_MULTIPLE.equals(source.getAction());
        if (!multiple && !Intent.ACTION_SEND.equals(source.getAction())) throw new Rejected("invalid");
        Selection selection = new Selection();
        Bundle extras = source.getExtras();
        Object text = extras == null ? null : extras.get(Intent.EXTRA_TEXT);
        if (multiple && text instanceof List<?>) {
            List<?> list = (List<?>) text;
            if (list.size() > MAX_FILES) throw new Rejected("limits");
            for (Object item : list) selection.append(item);
        } else {
            selection.append(text);
        }
        // Android commonly mirrors EXTRA_STREAM/TEXT into ClipData. Only use a
        // missing representation, and never coerce a URI or an embedded intent to text.
        boolean useClipText = selection.text.length() == 0;
        Object streams = extras == null ? null : extras.get(Intent.EXTRA_STREAM);
        if (multiple && streams instanceof List<?>) {
            List<?> list = (List<?>) streams;
            if (list.size() > MAX_FILES) throw new Rejected("limits");
            for (Object item : list) selection.stream(item);
        } else if (streams != null) {
            selection.stream(streams);
        }
        ClipData clip = source.getClipData();
        boolean useClipUris = selection.uris.isEmpty();
        if (clip != null && (useClipText || useClipUris)) {
            if (clip.getItemCount() > MAX_FILES) throw new Rejected("limits");
            for (int i = 0; i < clip.getItemCount(); i++) {
                ClipData.Item item = clip.getItemAt(i);
                if (useClipText) selection.append(item.getText());
                if (!useClipUris || item.getUri() == null) continue;
                Uri uri = item.getUri();
                if ("https".equalsIgnoreCase(uri.getScheme()) || "http".equalsIgnoreCase(uri.getScheme())) {
                    if (text == null && item.getText() == null) selection.append(uri.toString());
                } else {
                    selection.stream(uri);
                }
            }
        }
        if (selection.uris.isEmpty() && selection.text.length() == 0) throw new Rejected("invalid");
        if (!multiple && selection.uris.size() > 1) throw new Rejected("invalid");
        if (selection.text.toString().getBytes(StandardCharsets.UTF_8).length > MAX_TEXT_BYTES) {
            throw new Rejected("limits");
        }
        if (!selection.uris.isEmpty() && (source.getFlags() & Intent.FLAG_GRANT_READ_URI_PERMISSION) == 0) {
            throw new Rejected("unreadable");
        }
        return selection;
    }

    private String displayName(ContentResolver resolver, Uri uri, String fallback) {
        try (Cursor cursor = resolver.query(uri, new String[]{OpenableColumns.DISPLAY_NAME},
                null, null, null, cancellation)) {
            if (cursor != null && cursor.moveToFirst()) {
                String name = cursor.getString(0);
                if (name != null && !name.isEmpty() && name.length() <= 255) return name;
            }
        } catch (RuntimeException ignored) {
            // Some providers grant stream access but do not expose metadata.
        }
        return fallback;
    }

    private void stage(Context context, Selection selection) {
        File root = new File(context.getCacheDir(), STAGING);
        File directory = new File(root, "batch-" + UUID.randomUUID());
        boolean owned = false;
        Pending result = null;
        String error = null;
        try {
            if (!root.mkdir() && !root.isDirectory()) throw new Rejected("unreadable");
            String[] batches = root.list();
            if (batches == null) throw new Rejected("unreadable");
            if (batches.length > 0) throw new Rejected("busy");
            if (!directory.mkdir()) throw new Rejected("unreadable");
            owned = true;
            long remaining = MAX_BATCH_BYTES;
            byte[] buffer = selection.uris.isEmpty() ? null : new byte[64 * 1024];
            JSONArray files = new JSONArray();
            ContentResolver resolver = context.getContentResolver();
            for (Uri uri : selection.uris) {
                File file = new File(directory, "item-" + (files.length() + 1));
                long size = copy(resolver, uri, file, Math.min(MAX_FILE_BYTES, remaining), buffer);
                remaining -= size;
                BitmapFactory.Options bounds = new BitmapFactory.Options();
                bounds.inJustDecodeBounds = true;
                BitmapFactory.decodeFile(file.getAbsolutePath(), bounds);
                String extension = extension(bounds.outMimeType);
                String mime = extension != null ? bounds.outMimeType : resolver.getType(uri);
                if (mime != null) {
                    int parameters = mime.indexOf(';');
                    if (parameters >= 0) mime = mime.substring(0, parameters);
                    mime = mime.trim().toLowerCase(Locale.ROOT);
                }
                if (extension != null) {
                    if (bounds.outWidth <= 0 || bounds.outHeight <= 0) throw new Rejected("unsupported");
                    if (bounds.outWidth > MAX_EDGE || bounds.outHeight > MAX_EDGE
                            || (long) bounds.outWidth * bounds.outHeight > MAX_PIXELS) {
                        throw new Rejected("limits");
                    }
                } else if (mime != null && mime.startsWith("image/")) {
                    throw new Rejected("unsupported");
                }
                files.put(new JSONObject()
                        .put("mimeType", mime == null ? "application/octet-stream" : mime)
                        .put("name", displayName(resolver, uri, file.getName() + (extension == null ? "" : extension)))
                        .put("size", size));
            }
            result = new Pending(directory, new JSONObject()
                    .put("directory", directory.getAbsolutePath())
                    .put("text", selection.text.toString())
                    .put("files", files).toString());
        } catch (Rejected rejected) {
            error = rejected.code;
        } catch (IOException | JSONException | RuntimeException failure) {
            error = "unreadable";
        } finally {
            if (owned && result == null) remove(directory);
            final Pending ready = result;
            final String code = error;
            MAIN.post(() -> finishCopy(ready, code));
        }
    }

    private long copy(ContentResolver resolver, Uri uri, File file, long limit, byte[] buffer)
            throws IOException, Rejected {
        cancellation.throwIfCanceled();
        try (AssetFileDescriptor descriptor = resolver.openAssetFileDescriptor(uri, "r", cancellation)) {
            if (descriptor == null) throw new Rejected("unreadable");
            if (descriptor.getLength() > limit) throw new Rejected("limits");
            try (InputStream input = descriptor.createInputStream();
                 FileOutputStream output = new FileOutputStream(file)) {
                long total = 0;
                int count;
                while ((count = input.read(buffer, 0, (int) Math.min(buffer.length, limit - total + 1))) != -1) {
                    cancellation.throwIfCanceled();
                    if (count == 0) throw new Rejected("unreadable");
                    if (count > limit - total) throw new Rejected("limits");
                    output.write(buffer, 0, count);
                    total += count;
                }
                if (total == 0) throw new Rejected("unsupported");
                return total;
            }
        }
    }

    private static String extension(String mime) {
        if (mime == null) return null;
        switch (mime) {
            case "image/png": return ".png";
            case "image/jpeg": return ".jpg";
            case "image/gif": return ".gif";
            case "image/webp": return ".webp";
            case "image/bmp":
            case "image/x-ms-bmp": return ".bmp";
            case "image/heic":
            case "image/heic-sequence": return ".heic";
            case "image/heif":
            case "image/heif-sequence": return ".heif";
            case "image/avif": return ".avif";
            default: return null;
        }
    }

    private void finishCopy(Pending ready, String error) {
        copying = false;
        if (isFinishing() || isDestroyed()) {
            if (ready != null) remove(ready.directory);
            return;
        }
        if (ready == null) {
            showError(error);
            return;
        }
        pending = ready;
        MAIN.postDelayed(() -> {
            if (pending == ready) {
                pending = null;
                remove(ready.directory);
            }
        }, 60_000);
        // Only a one-time token reaches MainActivity. No grant or supplier URI leaves this activity.
        try {
            startActivity(PaseoNotifications.openApp(this).putExtra(EXTRA_SHARE, ready.token));
        } catch (RuntimeException failure) {
            pending = null;
            remove(ready.directory);
        } finally {
            finish();
        }
    }

    private void showError(String error) {
        try {
            startActivity(PaseoNotifications.openApp(this).putExtra(EXTRA_SHARE_ERROR, error));
        } catch (RuntimeException ignored) {
            // Android rejected the forward; there is no copied batch to keep.
        } finally {
            finish();
        }
    }

    static String take(String token) {
        if (pending == null || !pending.token.equals(token)) return null;
        String payload = pending.payload;
        pending = null;
        return payload;
    }

    static void recoverCache(Context context) {
        if (swept) return;
        swept = true;
        // Process death can skip the Rust lease destructor; this private
        // directory contains at most one batch and no supplier URIs.
        File root = new File(context.getCacheDir(), STAGING);
        File[] batches = root.listFiles();
        if (batches != null) for (File batch : batches) remove(batch);
        root.delete();
    }

    private static void remove(File directory) {
        File[] files = directory.listFiles();
        if (files != null) for (File file : files) file.delete();
        directory.delete();
    }
}
