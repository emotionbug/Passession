package sh.paseo.sessions;

import android.app.Activity;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;

/**
 * Trampoline for {@code psess://h/} links. A link opened from another app starts
 * this activity inside that app's task; forwarding with NEW_TASK moves the
 * launch into the package task, so a second MainActivity is never created in
 * someone else's task. The forward is the launcher's own intent with the link in
 * {@link PsessBridge#EXTRA_LINK} (see {@link PsessNotifications#openApp}). No UI:
 * it finishes in onCreate.
 */
public class PsessLinkActivity extends Activity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Intent source = getIntent();
        Uri link = source.getData();
        if (Intent.ACTION_VIEW.equals(source.getAction()) && link != null
                && "psess".equals(link.getScheme()) && "h".equals(link.getAuthority())
                && link.getQuery() == null && link.getFragment() == null) {
            startActivity(PsessNotifications.openApp(this).putExtra(PsessBridge.EXTRA_LINK, link.toString()));
        }
        finish();
    }
}
