package com.archicraft;

import android.content.ClipData;
import android.content.Intent;
import android.content.SharedPreferences;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;
import android.os.Looper;
import android.provider.OpenableColumns;
import android.util.Log;
import android.view.KeyEvent;
import android.view.View;
import android.view.Window;
import android.view.WindowManager;

import com.google.androidgamesdk.GameActivity;

import org.json.JSONObject;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * GameActivity shell for ArchiCraft with the Storage Access Framework.
 *
 * <p>The whole app (egui UI + wgpu rendering + IFCX model) lives in native Rust
 * (`libarchicraft_android.so`, `android_main`). This class loads the library,
 * enables hardware acceleration and immersive fullscreen, and answers the
 * document pickers: the chosen document is staged as a copy under
 * {@code getExternalFilesDir()/media/}, its {@code content://} URI is
 * remembered, and the answer is queued as JSON for the Rust side to poll once
 * per frame ({@link #safPoll()} / {@link #intentPoll()}). Every save is pushed
 * back to the remembered URI with {@link #safCommit(String)}.</p>
 */
public class ArchiCraftActivity extends GameActivity {
    static {
        System.loadLibrary("archicraft_android");
    }

    private static final String TAG = "ArchiCraft";

    private static final int REQ_OPEN = 0x5043;
    private static final int REQ_SAVE = 0x5044;

    /** Maps a staged path to the SAF URI it was copied from / must be written to. */
    private static final String PREFS = "archicraft_saf_uri_map";

    /** Picker answers, one JSON object each; polled by the Rust side. */
    private final ConcurrentLinkedQueue<String> results = new ConcurrentLinkedQueue<>();

    /** Documents the system handed the app (ACTION_VIEW), staged and waiting to be opened. */
    private final ConcurrentLinkedQueue<String> intentPaths = new ConcurrentLinkedQueue<>();

    /** Staging copies run off the UI thread: a large document must not freeze the picker. */
    private final ExecutorService io = Executors.newSingleThreadExecutor();

    /** Which picker is open; only one at a time (the app asks for one and waits). */
    private volatile String pendingKind;
    private volatile String suggestedSaveName;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Window window = getWindow();
        if (window != null) {
            window.setFlags(
                WindowManager.LayoutParams.FLAG_HARDWARE_ACCELERATED,
                WindowManager.LayoutParams.FLAG_HARDWARE_ACCELERATED);
            window.getDecorView().setSystemUiVisibility(
                View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                | View.SYSTEM_UI_FLAG_FULLSCREEN
                | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY);
        }
        handleIncomingFiles(getIntent());
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        handleIncomingFiles(intent);
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus) {
            View decor = getWindow() != null ? getWindow().getDecorView() : null;
            if (decor != null) {
                decor.setSystemUiVisibility(
                    View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                    | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                    | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                    | View.SYSTEM_UI_FLAG_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY);
            }
        }
    }

    // ---------------------------------------------------------------- SAF ---

    /**
     * Starts the system open picker. The answer is queued for {@link #safPoll()};
     * the Rust side polls once per frame, so nothing blocks here (no ANR).
     */
    public void safRequestOpen() {
        runOnUiThread(() -> {
            pendingKind = "open";
            try {
                Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
                intent.addCategory(Intent.CATEGORY_OPENABLE);
                intent.setType("*/*");
                intent.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, false);
                intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION
                    | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
                startActivityForResult(intent, REQ_OPEN);
            } catch (Exception e) {
                Log.e(TAG, "Could not open the document picker", e);
                enqueueError("open", "Could not open the document picker: " + e);
            }
        });
    }

    /**
     * Starts the system save picker suggesting {@code suggestedName}. The staged
     * path it answers with is the path the app writes to; {@link #safCommit}
     * copies that file to the chosen document.
     */
    public void safRequestSave(String suggestedName) {
        runOnUiThread(() -> {
            pendingKind = "save";
            String name = safeName(suggestedName == null || suggestedName.isEmpty()
                ? "untitled.ifcx" : suggestedName);
            suggestedSaveName = name;
            try {
                Intent intent = new Intent(Intent.ACTION_CREATE_DOCUMENT);
                intent.addCategory(Intent.CATEGORY_OPENABLE);
                intent.setType(mimeFor(name));
                intent.putExtra(Intent.EXTRA_TITLE, name);
                intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION
                    | Intent.FLAG_GRANT_WRITE_URI_PERMISSION
                    | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
                startActivityForResult(intent, REQ_SAVE);
            } catch (Exception e) {
                Log.e(TAG, "Could not open the save picker", e);
                enqueueError("save", "Could not open the save picker: " + e);
            }
        });
    }

    /** The next picker answer as JSON, or {@code null} while none is queued. */
    public String safPoll() {
        return results.poll();
    }

    /** The next staged document the system handed the app, or {@code null}. */
    public String intentPoll() {
        return intentPaths.poll();
    }

    /**
     * Writes the staged file at {@code path} back to the document the user chose.
     *
     * @return {@code "OK"} after a write, {@code "NONE"} for a path that never
     *         went through a picker, or {@code "ERROR:<message>"} when the
     *         provider refused the write.
     */
    public String safCommit(String path) {
        try {
            String uriText = getSharedPreferences(PREFS, MODE_PRIVATE)
                .getString("uri:" + path, null);
            if (uriText == null) uriText = uriForSibling(path);
            if (uriText == null) return "NONE";
            Uri uri = Uri.parse(uriText);
            if (!"content".equalsIgnoreCase(uri.getScheme())) {
                return "ERROR: only content:// URIs are supported";
            }
            File source = new File(path);
            if (!source.isFile()) return "ERROR: staged file does not exist: " + path;
            // Open (and verify) the source first: a missing source must never
            // truncate the document the user chose down to 0 bytes.
            try (InputStream in = new FileInputStream(source)) {
                OutputStream out = getContentResolver().openOutputStream(uri, "w");
                if (out == null) {
                    return "ERROR: the document provider did not open an output stream";
                }
                try (OutputStream target = out) {
                    byte[] buffer = new byte[64 * 1024];
                    int count;
                    long total = 0;
                    while ((count = in.read(buffer)) != -1) {
                        target.write(buffer, 0, count);
                        total += count;
                    }
                    target.flush();
                    Log.i(TAG, "Committed " + total + " bytes to " + uri);
                }
            }
            return "OK";
        } catch (Exception e) {
            Log.e(TAG, "Could not write the selected document", e);
            return "ERROR: could not write the selected document: " + e.getMessage();
        }
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode != REQ_OPEN && requestCode != REQ_SAVE) return;
        String kind = requestCode == REQ_OPEN ? "open" : "save";
        pendingKind = null;
        if (resultCode != RESULT_OK || data == null) {
            enqueueCancel(kind);
            return;
        }
        if (requestCode == REQ_SAVE) {
            Uri uri = data.getData();
            if (uri == null) {
                enqueueCancel(kind);
                return;
            }
            persistPermission(uri, data);
            try {
                String name = displayName(uri);
                // DocumentsUI lets the user drop the extension the app asked to
                // save; keep it, so the staged path ends the way the app writes it.
                name = keepSuggestedExtension(name, suggestedSaveName);
                suggestedSaveName = null;
                File stage = newStageFile(name);
                rememberUri(stage, uri);
                enqueueOk(kind, stage.getAbsolutePath());
            } catch (Exception e) {
                enqueueError(kind, "Could not stage the chosen document: " + e);
            }
            return;
        }
        Uri uri = data.getData();
        if (uri == null) {
            enqueueCancel(kind);
            return;
        }
        persistPermission(uri, data);
        // The copy can be large; the Rust side keeps asking safPoll() each frame.
        io.execute(() -> {
            try {
                File stage = newStageFile(displayName(uri));
                copyUriToFile(uri, stage);
                rememberUri(stage, uri);
                enqueueOk("open", stage.getAbsolutePath());
            } catch (Exception e) {
                Log.e(TAG, "Could not stage the chosen document", e);
                enqueueError("open", "Could not open the chosen document: " + e);
            }
        });
    }

    // ------------------------------------------------------------ staging ---

    /** The working copy directory: {@code Android/data/<pkg>/files/media}. */
    private File mediaDir() {
        File base = getExternalFilesDir(null);
        if (base == null) base = getFilesDir();
        File dir = new File(base, "media");
        if (!dir.mkdirs() && !dir.isDirectory()) {
            Log.w(TAG, "Could not create the staging directory " + dir);
        }
        return dir;
    }

    /**
     * The staged path for a document of that name. A name already staged for a
     * different document gets a {@code " (2)"} suffix, because the staged path
     * is the key that maps back to the document the user picked: two documents
     * sharing one path would overwrite each other on save.
     */
    private File newStageFile(String name) throws Exception {
        File dir = mediaDir();
        String safe = safeName(name == null ? "imported.ifcx" : name);
        String stem = safe;
        String extension = "";
        int dot = safe.lastIndexOf('.');
        if (dot > 0) {
            stem = safe.substring(0, dot);
            extension = safe.substring(dot);
        }
        for (int attempt = 1; attempt <= 10000; attempt++) {
            String candidate = attempt == 1 ? safe : stem + " (" + attempt + ")" + extension;
            File file = new File(dir, candidate);
            if (!file.exists()) return file;
        }
        throw new Exception("Could not find a free staged name in " + dir);
    }

    private static String safeName(String name) {
        String clean = name.replace('\\', '/');
        int slash = clean.lastIndexOf('/');
        if (slash >= 0) clean = clean.substring(slash + 1);
        clean = clean.replaceAll("[^A-Za-z0-9._() -]", "_").trim();
        if (clean.isEmpty() || clean.equals(".") || clean.equals("..")) return "untitled.ifcx";
        return clean;
    }

    private String displayName(Uri uri) {
        try (Cursor cursor = getContentResolver().query(uri, null, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) {
                int index = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME);
                if (index >= 0) return safeName(cursor.getString(index));
            }
        } catch (Exception ignored) { }
        String segment = uri.getLastPathSegment();
        return segment == null ? "document.ifcx" : safeName(segment);
    }

    private static String keepSuggestedExtension(String name, String suggested) {
        if (name == null || suggested == null) return name;
        int dot = name.lastIndexOf('.');
        if (dot > 0 && dot < name.length() - 1) return name;
        int suggestedDot = suggested.lastIndexOf('.');
        if (suggestedDot <= 0 || suggestedDot >= suggested.length() - 1) return name;
        return name + suggested.substring(suggestedDot);
    }

    private void persistPermission(Uri uri, Intent data) {
        try {
            int flags = data.getFlags()
                & (Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
            if (flags != 0) {
                getContentResolver().takePersistableUriPermission(uri, flags);
            }
        } catch (Exception e) {
            Log.i(TAG, "Provider did not offer a persistable grant for " + uri, e);
        }
    }

    private void rememberUri(File path, Uri uri) {
        if (uri == null || !"content".equalsIgnoreCase(uri.getScheme())) {
            Log.w(TAG, "Refusing to remember a non-content URI for " + path);
            return;
        }
        getSharedPreferences(PREFS, MODE_PRIVATE).edit()
            .putString("uri:" + path.getAbsolutePath(), uri.toString())
            .commit();
    }

    /** The remembered URI of a staged path whose extension the app rewrote. */
    private String uriForSibling(String path) {
        File file = new File(path);
        String name = file.getName();
        int dot = name.lastIndexOf('.');
        String stem = dot > 0 ? name.substring(0, dot) : name;
        String fallback = null;
        try {
            for (java.util.Map.Entry<String, ?> entry
                    : getSharedPreferences(PREFS, MODE_PRIVATE).getAll().entrySet()) {
                if (!entry.getKey().startsWith("uri:")
                        || !(entry.getValue() instanceof String uriText)) continue;
                String staged = entry.getKey().substring("uri:".length());
                String stagedName = new File(staged).getName();
                int stagedDot = stagedName.lastIndexOf('.');
                String stagedStem = stagedDot > 0 ? stagedName.substring(0, stagedDot) : stagedName;
                if (stagedName.equals(name)) return uriText;
                if (fallback == null && stagedStem.equals(stem)) fallback = uriText;
            }
        } catch (Exception e) {
            Log.w(TAG, "Could not look up the staged document", e);
        }
        return fallback;
    }

    private void copyUriToFile(Uri uri, File destination) throws Exception {
        try (InputStream in = getContentResolver().openInputStream(uri)) {
            if (in == null) {
                throw new Exception("the document provider did not open the selected file");
            }
            try (FileOutputStream out = new FileOutputStream(destination)) {
                byte[] buffer = new byte[256 * 1024];
                int count;
                while ((count = in.read(buffer)) != -1) out.write(buffer, 0, count);
                out.flush();
            }
        }
    }

    private static String mimeFor(String fileName) {
        String lower = fileName.toLowerCase(Locale.ROOT);
        if (lower.endsWith(".ifcx")) return "application/octet-stream";
        if (lower.endsWith(".json")) return "application/json";
        if (lower.endsWith(".zip")) return "application/zip";
        return "application/octet-stream";
    }

    // ------------------------------------------------------ intents (VIEW) ---

    /**
     * Stages every document the system handed the app (an {@code ACTION_VIEW}
     * on an {@code .ifcx}) and queues its path for {@link #intentPoll()}. The
     * copy runs off the UI thread; the native loop is woken so the app asks
     * for the path even if the user does not touch the screen.
     */
    private void handleIncomingFiles(Intent intent) {
        if (intent == null) return;
        if (!Intent.ACTION_VIEW.equals(intent.getAction())
                && !Intent.ACTION_SEND.equals(intent.getAction())) return;
        List<Uri> uris = new ArrayList<>();
        ClipData clip = intent.getClipData();
        if (clip != null) {
            for (int i = 0; i < clip.getItemCount(); i++) {
                Uri uri = clip.getItemAt(i).getUri();
                if (uri != null) uris.add(uri);
            }
        } else if (intent.getData() != null) {
            uris.add(intent.getData());
        }
        if (uris.isEmpty()) return;
        for (Uri uri : uris) persistPermission(uri, intent);
        io.execute(() -> {
            for (Uri uri : uris) {
                try {
                    File stage = newStageFile(displayName(uri));
                    copyUriToFile(uri, stage);
                    rememberUri(stage, uri);
                    intentPaths.offer(stage.getAbsolutePath());
                    wakeNativeLoop();
                    Log.i(TAG, "Incoming document staged: " + stage.getAbsolutePath());
                } catch (Exception e) {
                    Log.e(TAG, "Could not stage the document the system handed us", e);
                }
            }
        });
    }

    /**
     * Wakes the native event loop. egui only draws when something asks for a
     * frame, so a queued answer would otherwise wait for the next touch.
     */
    private void wakeNativeLoop() {
        Runnable wake = () -> {
            try {
                dispatchKeyEvent(new KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_UNKNOWN));
                dispatchKeyEvent(new KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_UNKNOWN));
            } catch (Throwable ignored) { }
        };
        if (Looper.myLooper() == Looper.getMainLooper()) wake.run();
        else runOnUiThread(wake);
    }

    // ------------------------------------------------------------- queue ----

    private void enqueueOk(String kind, String path) {
        try {
            JSONObject value = new JSONObject();
            value.put("kind", kind);
            value.put("status", "ok");
            value.put("path", path);
            results.offer(value.toString());
        } catch (Exception e) {
            enqueueError(kind, "Could not encode the picker answer: " + e);
        }
    }

    private void enqueueCancel(String kind) {
        try {
            JSONObject value = new JSONObject();
            value.put("kind", kind);
            value.put("status", "cancel");
            results.offer(value.toString());
        } catch (Exception e) {
            Log.e(TAG, "Could not encode the cancellation", e);
        }
    }

    private void enqueueError(String kind, String message) {
        try {
            JSONObject value = new JSONObject();
            value.put("kind", kind);
            value.put("status", "error");
            value.put("message", message == null ? "Unknown Android file picker error" : message);
            results.offer(value.toString());
        } catch (Exception e) {
            Log.e(TAG, "Could not encode the picker error", e);
        }
    }
}
