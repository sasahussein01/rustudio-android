package com.logosforgestudios.rustudio;

import android.app.AlarmManager;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.Context;
import android.content.Intent;
import android.os.Build;
import android.os.SystemClock;
import android.util.Log;

import java.io.File;
import java.io.FileInputStream;

/**
 * The watchdog for the MCP tunnel. The Rust side writes the time to
 * files/state/mcp_heartbeat every 20 seconds. An alarm wakes the service every
 * ten minutes, renews the wake lock and checks that file; if it is stale the
 * app was stopped by Android, and a notification says so and opens rustudio
 * (an app cannot open its own window from the background on Android 12+).
 */
final class McpWatch {
    private static final String TAG = "RustudioMcpWatch";
    private static final String CHANNEL = "rustudio_mcp_alert";
    private static final int ALERT_ID = 0x52535456;
    private static final long EVERY_MS = 10L * 60L * 1000L;

    private McpWatch() {}

    /** Seconds since the last heartbeat, or -1 when there is none. */
    static long beatAgeSeconds(Context c) {
        try {
            File f = new File(c.getFilesDir(), "state/mcp_heartbeat");
            if (!f.exists()) {
                return -1;
            }
            byte[] buf = new byte[32];
            FileInputStream in = new FileInputStream(f);
            int n = in.read(buf);
            in.close();
            long t = Long.parseLong(new String(buf, 0, Math.max(n, 0)).trim());
            return Math.max(0, System.currentTimeMillis() / 1000L - t);
        } catch (Throwable t) {
            return -1;
        }
    }

    static boolean bootNoticeWanted(Context c) {
        try {
            return new File(c.getFilesDir(), "state/mcp_notify_after_reboot").exists();
        } catch (Throwable t) {
            return false;
        }
    }

    private static PendingIntent watchIntent(Context c) {
        Intent i = new Intent(c, McpTunnelService.class);
        i.setAction(McpTunnelService.ACTION_WATCHDOG);
        int flags = PendingIntent.FLAG_UPDATE_CURRENT;
        if (Build.VERSION.SDK_INT >= 23) {
            flags |= PendingIntent.FLAG_IMMUTABLE;
        }
        return PendingIntent.getService(c, 3, i, flags);
    }

    static void schedule(Context c) {
        try {
            AlarmManager am = (AlarmManager) c.getSystemService(Context.ALARM_SERVICE);
            if (am == null) {
                return;
            }
            long at = SystemClock.elapsedRealtime() + EVERY_MS;
            if (Build.VERSION.SDK_INT >= 23) {
                am.setAndAllowWhileIdle(AlarmManager.ELAPSED_REALTIME_WAKEUP, at, watchIntent(c));
            } else {
                am.set(AlarmManager.ELAPSED_REALTIME_WAKEUP, at, watchIntent(c));
            }
        } catch (Throwable t) {
            Log.w(TAG, "schedule: " + t);
        }
    }

    static void cancel(Context c) {
        try {
            AlarmManager am = (AlarmManager) c.getSystemService(Context.ALARM_SERVICE);
            if (am != null) {
                am.cancel(watchIntent(c));
            }
        } catch (Throwable t) {
            Log.w(TAG, "cancel: " + t);
        }
        clearAlert(c);
    }

    static void alert(Context c, String title, String text) {
        try {
            NotificationManager nm = (NotificationManager) c.getSystemService(Context.NOTIFICATION_SERVICE);
            if (nm == null) {
                return;
            }
            if (Build.VERSION.SDK_INT >= 26) {
                NotificationChannel ch = new NotificationChannel(CHANNEL, "Agent link down", NotificationManager.IMPORTANCE_HIGH);
                ch.setDescription("Tells you when Android stopped rustudio and the agent link is down");
                nm.createNotificationChannel(ch);
            }
            Intent open = new Intent(c, RustudioActivity.class);
            open.setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_NEW_TASK);
            int flags = PendingIntent.FLAG_UPDATE_CURRENT;
            if (Build.VERSION.SDK_INT >= 23) {
                flags |= PendingIntent.FLAG_IMMUTABLE;
            }
            PendingIntent content = PendingIntent.getActivity(c, 4, open, flags);
            Notification.Builder b = Build.VERSION.SDK_INT >= 26
                    ? new Notification.Builder(c, CHANNEL)
                    : new Notification.Builder(c);
            b.setContentTitle(title)
                    .setContentText(text)
                    .setSmallIcon(android.R.drawable.stat_notify_error)
                    .setAutoCancel(true)
                    .setContentIntent(content);
            nm.notify(ALERT_ID, b.build());
        } catch (Throwable t) {
            Log.w(TAG, "alert: " + t);
        }
    }

    static void clearAlert(Context c) {
        try {
            NotificationManager nm = (NotificationManager) c.getSystemService(Context.NOTIFICATION_SERVICE);
            if (nm != null) {
                nm.cancel(ALERT_ID);
            }
        } catch (Throwable t) {
            Log.w(TAG, "clearAlert: " + t);
        }
    }
}
