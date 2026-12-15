package sh.paseo.sessions;

import android.content.Intent;
import android.content.res.Configuration;
import android.os.Build;
import android.os.Bundle;
import android.window.OnBackInvokedCallback;
import android.window.OnBackInvokedDispatcher;

import dev.makepad.android.MakepadActivity;
import dev.makepad.android.MakepadNative;

/**
 * Launcher activity: the unmodified Makepad activity plus the PSESS platform
 * bridge (psess-gui-platform `android` module). Rust calls the public
 * {@code psess*} methods through JNI.
 */
public class MainActivity extends MakepadActivity {
    private PsessBridge bridge;
    private final PsessWebViews webViews = new PsessWebViews(this);
    private OnBackInvokedCallback backCallback;

    @Override
    public void onCreate(Bundle savedInstanceState) {
        PsessShareActivity.recoverCache(this);
        // Rust may call into the bridge from the Makepad startup that
        // super.onCreate triggers, so it exists first.
        bridge = new PsessBridge(this);
        super.onCreate(savedInstanceState);
        bridge.attachViews();
        // A recreated activity (process killed behind the browser or another app) gets its
        // first launch intent again: that link or notification tap was already opened.
        if (savedInstanceState == null) bridge.onIntent(getIntent());
        if (Build.VERSION.SDK_INT >= 33) {
            // DEFAULT leaves the IME's higher-priority dismissal ahead of app navigation.
            backCallback = () -> {
                if (!dismissTextActionsOnBack()) MakepadNative.onBackPressed();
            };
            getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                    OnBackInvokedDispatcher.PRIORITY_DEFAULT, backCallback);
        }
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        bridge.onIntent(intent);
    }

    @Override
    protected void onResume() {
        super.onResume();
        bridge.onResume();
        webViews.setResumed(true);
    }

    @Override
    public void onConfigurationChanged(Configuration configuration) {
        super.onConfigurationChanged(configuration);
        PsessBridge.nativeEvent("appearanceChanged", "{}");
    }

    @Override
    protected void onPause() {
        webViews.setResumed(false);
        bridge.onPause();
        super.onPause();
    }

    @Override
    protected void onDestroy() {
        if (Build.VERSION.SDK_INT >= 33 && backCallback != null) {
            getOnBackInvokedDispatcher().unregisterOnBackInvokedCallback(backCallback);
            backCallback = null;
        }
        // The live activity finishing ends the native app (MakepadActivity), so
        // its tailnet node closes and the foreground service must go with it.
        if (isFinishing() && isLiveActivity()) PsessTailnetService.close();
        webViews.close();
        bridge.onDestroy();
        super.onDestroy();
    }

    /**
     * Back goes to the shell first. Makepad's default also finishes the
     * activity; here the shell's unhandled Back moves the task to the
     * background instead (remote sessions keep running).
     */
    @Override
    @SuppressWarnings("deprecation")
    public void onBackPressed() {
        if (!dismissTextActionsOnBack()) MakepadNative.onBackPressed();
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        bridge.onActivityResult(requestCode, resultCode, data);
    }

    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] grantResults) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
        bridge.onRequestPermissionsResult(requestCode, permissions, grantResults);
    }

    public String psessCall(String method, String args) {
        return bridge.call(method, args);
    }

    public void psessCallAsync(long id, String method, String args) {
        bridge.callAsync(id, method, args);
    }

    /** Blocking JNI entry point; the caller must be a native worker thread. */
    public byte[] psessTailnetKey(String identity, boolean delete, boolean hasState) throws Exception {
        return PsessTailnetKeys.access(getApplicationContext(), identity, delete, hasState);
    }

    public void psessAudioPlay(long request, byte[] pcm16, int channels, int sampleRate) {
        bridge.audio().play(request, pcm16, channels, sampleRate);
    }

    public void psessAudioCancel() {
        bridge.audio().cancel();
    }

    public boolean psessWebViewSupported() {
        return webViews.supported();
    }

    public void psessWebViewCreate(long id, String html, String bootstrap, int background) {
        webViews.create(id, html, bootstrap, background);
    }

    public void psessWebViewPlace(long id, int x, int y, int width, int height,
                                  int left, int top, int clipWidth, int clipHeight, double dpi) {
        webViews.place(id, x, y, width, height, left, top, clipWidth, clipHeight, dpi);
    }

    public void psessWebViewEvaluate(long id, String script) {
        webViews.evaluate(id, script);
    }

    public void psessWebViewBlur(long id) {
        webViews.blur(id);
    }

    public void psessWebViewDestroy(long id) {
        webViews.destroy(id);
    }
}
