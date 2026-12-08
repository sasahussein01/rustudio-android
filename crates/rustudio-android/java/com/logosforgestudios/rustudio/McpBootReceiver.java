package com.logosforgestudios.rustudio;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;

/**
 * After the phone restarts: only when the person turned the option on, post a
 * notification that opens rustudio. Android does not let an app open its own
 * window from the background, so this is the most that can be done.
 */
public class McpBootReceiver extends BroadcastReceiver {
    @Override
    public void onReceive(Context context, Intent intent) {
        try {
            if (intent != null && Intent.ACTION_BOOT_COMPLETED.equals(intent.getAction())
                    && McpWatch.bootNoticeWanted(context)) {
                McpWatch.alert(context, "The phone restarted",
                        "Tap to open rustudio. The agent link reopens by itself.");
            }
        } catch (Throwable t) {
            // never crash a boot broadcast
        }
    }
}
