package sh.paseo.sessions;

import android.content.Context;

import com.google.firebase.FirebaseOptions;
import com.google.firebase.messaging.FirebaseMessaging;

/** Optional Firebase provisioning and FCM registration tokens. */
final class PsessPush {
    private PsessPush() {}

    /**
     * Builds without google-services.json cannot issue push tokens; that is a
     * packaging fact, not a runtime failure.
     */
    static boolean provisioned(Context context) {
        // Check the generated options without trying to start an unconfigured app.
        return FirebaseOptions.fromResource(context) != null;
    }

    /** The FCM registration token Expo exchanges (Messaging 24 `getToken`). */
    static void token(Context context, long id) {
        try {
            if (!provisioned(context)) {
                PsessBridge.nativeResult(id, PsessBridge.error("push_unavailable", "Push notifications are not available in this build."));
                return;
            }
            // FCM may render the first alert itself, before any local notification.
            PsessNotifications.ensureChannel(context);
            FirebaseMessaging.getInstance().getToken().addOnCompleteListener(task -> {
                if (task.isSuccessful() && task.getResult() != null) {
                    PsessBridge.nativeResult(id, PsessBridge.ok(task.getResult()));
                } else {
                    tokenFailure(id, task.getException());
                }
            });
        } catch (RuntimeException error) {
            tokenFailure(id, error);
        }
    }

    private static void tokenFailure(long id, Exception error) {
        // Messaging can wrap its IOException in an ExecutionException. Never
        // surface the SDK's exception text or token data in a toast.
        for (Throwable cause = error; cause != null; cause = cause.getCause()) {
            String message = cause.getMessage();
            if ("SERVICE_NOT_AVAILABLE".equals(message) || "INTERNAL_SERVER_ERROR".equals(message)
                    || "InternalServerError".equals(message)) {
                PsessBridge.nativeResult(id, PsessBridge.error("push_retryable",
                        "Firebase is temporarily unavailable. Check your connection. Push registration will retry."));
                return;
            }
        }
        PsessBridge.nativeResult(id, PsessBridge.error("push_token",
                "Firebase could not register this device. Check Google Play services and the app’s Firebase configuration."));
    }
}
