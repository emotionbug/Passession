package dev.makepad.android;

import android.util.Log;
import java.util.Arrays;
import java.util.function.LongConsumer;

public class MakepadWebSocketReader implements Runnable {
    private final MakepadWebSocket mWebSocket;

    public MakepadWebSocketReader(MakepadWebSocket webSocket) {
        mWebSocket = webSocket;
    }

    private void post(LongConsumer deliver) {
        MakepadActivity.NETWORK_CALLBACKS.post(() -> {
            // Native close frees the callback pointer when it returns. Finish
            // borrowing it before close can clear it, even across recreation.
            synchronized (mWebSocket) {
                long callback = mWebSocket.getMakepadCallback();
                if (callback != 0) deliver.accept(callback);
            }
        });
    }

    @Override
    public void run() {
        try {
            byte[] rawbuffer = new byte[1024*1024];
            int readBytes;

            while ((readBytes = mWebSocket.getInputStream().read(rawbuffer)) != -1) {
                byte[] message = Arrays.copyOfRange(rawbuffer, 0, readBytes);
                post(callback -> MakepadNative.onWebSocketMessage(message, callback));
            }
            post(callback -> MakepadActivity.webSocketConnectionDone(mWebSocket.getMakepadRequestId(), callback));
        } catch (Exception e) {
            post(callback -> MakepadNative.onWebSocketError(e.toString(), callback));
            Log.e("Makepad", "exception: " + e);
        }
    }
}