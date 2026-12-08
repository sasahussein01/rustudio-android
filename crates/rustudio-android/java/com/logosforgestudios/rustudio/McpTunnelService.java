package com.logosforgestudios.rustudio;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.os.Build;
import android.os.IBinder;
import android.os.PowerManager;
import android.util.Log;

/**
 * Foreground service that keeps the MCP tunnel alive while rustudio is in the
 * background or the screen is off: a persistent notification, a partial wake
 * lock so the CPU is not suspended between pings, and a Stop action that
 * closes the tunnel's service the same way the panel does.
 *
 * Started and stopped from Rust (src/mcp/tunnel.rs) through
 * RustudioActivity.setMcpTunnelServiceActive, only while the public tunnel is
 * up. Every Android 12+/13+/14+ call is guarded, so a missing notification
 * permission or an OEM restriction never crashes the process.
 */
public class McpTunnelService extends Service {
    public static final String ACTION_START =
            "com.logosforgestudios.rustudio.action.MCP_TUNNEL_START";
    public static final String ACTION_STOP =
            "com.logosforgestudios.rustudio.action.MCP_TUNNEL_STOP";

    public static final String ACTION_WATCHDOG =
            "com.logosforgestudios.rustudio.action.MCP_TUNNEL_WATCHDOG";

    private static final String TAG = "RustudioMcpTunnel";
    private static final String CHANNEL_ID = "rustudio_mcp_tunnel";
    private static final String CHANNEL_NAME = "MCP tunnel";
    private static final String CHANNEL_DESC = "Keeps the AI agent connection open in the background";
    private static final int NOTIFICATION_ID = 0x52535455;
    private static final long WAKE_LOCK_TIMEOUT_MS = 12L * 60L * 60L * 1000L;

    private PowerManager.WakeLock wakeLock = null;
    private static volatile boolean running = false;

    public static boolean isRunning() {
        return running;
    }

    @Override
    public void onCreate() {
        super.onCreate();
        ensureNotificationChannel();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && ACTION_STOP.equals(intent.getAction())) {
            McpWatch.cancel(this);
            stopForegroundSafe();
            stopSelf();
            return START_NOT_STICKY;
        }
        if (intent != null && ACTION_WATCHDOG.equals(intent.getAction())) {
            McpWatch.schedule(this);
            long age = McpWatch.beatAgeSeconds(this);
            boolean alive = age >= 0 && age < 120;
            if (alive) {
                McpWatch.clearAlert(this);
            } else {
                McpWatch.alert(this, "The agent link is down",
                        "Android stopped rustudio. Tap to open it; the tunnel reopens by itself.");
            }
            if (!running && startForegroundSafe()) {
                running = true;
            }
            // Renew the wake lock: its timeout would otherwise end it after 12 hours.
            releaseWakeLock();
            acquireWakeLock();
            return START_STICKY;
        }
        if (!startForegroundSafe()) {
            stopSelf();
            return START_NOT_STICKY;
        }
        acquireWakeLock();
        running = true;
        McpWatch.schedule(this);
        // START_STICKY: if the system does kill the process, it restarts the
        // service, which brings the app's process back so the tunnel can be
        // reopened by the editor.
        return START_STICKY;
    }

    @Override
    public void onDestroy() {
        running = false;
        releaseWakeLock();
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    private void ensureNotificationChannel() {
        if (Build.VERSION.SDK_INT < 26) {
            return;
        }
        try {
            NotificationManager nm = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
            if (nm == null) {
                return;
            }
            NotificationChannel channel = new NotificationChannel(
                    CHANNEL_ID, CHANNEL_NAME, NotificationManager.IMPORTANCE_LOW);
            channel.setDescription(CHANNEL_DESC);
            channel.setShowBadge(false);
            nm.createNotificationChannel(channel);
        } catch (Throwable t) {
            Log.w(TAG, "notification channel: " + t);
        }
    }

    private Notification buildNotification() {
        Intent open = new Intent(this, RustudioActivity.class);
        open.setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_NEW_TASK);
        int flags = PendingIntent.FLAG_UPDATE_CURRENT;
        if (Build.VERSION.SDK_INT >= 23) {
            flags |= PendingIntent.FLAG_IMMUTABLE;
        }
        PendingIntent content = PendingIntent.getActivity(this, 1, open, flags);

        Intent stop = new Intent(this, McpTunnelService.class);
        stop.setAction(ACTION_STOP);
        PendingIntent stopIntent = PendingIntent.getService(this, 2, stop, flags);

        Notification.Builder b;
        if (Build.VERSION.SDK_INT >= 26) {
            b = new Notification.Builder(this, CHANNEL_ID);
        } else {
            b = new Notification.Builder(this);
        }
        b.setContentTitle("MCP tunnel is live")
                .setContentText("An AI agent can reach rustudio while this is showing")
                .setSmallIcon(android.R.drawable.stat_sys_upload_done)
                .setOngoing(true)
                .setShowWhen(false)
                .setContentIntent(content)
                .addAction(new Notification.Action.Builder(
                        android.R.drawable.ic_menu_close_clear_cancel, "Stop tunnel", stopIntent).build());
        return b.build();
    }

    private boolean startForegroundSafe() {
        try {
            Notification n = buildNotification();
            if (Build.VERSION.SDK_INT >= 29) {
                startForeground(NOTIFICATION_ID, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC);
            } else {
                startForeground(NOTIFICATION_ID, n);
            }
            return true;
        } catch (Throwable t) {
            Log.w(TAG, "startForeground failed: " + t);
            return false;
        }
    }

    private void stopForegroundSafe() {
        try {
            if (Build.VERSION.SDK_INT >= 24) {
                stopForeground(STOP_FOREGROUND_REMOVE);
            } else {
                stopForeground(true);
            }
        } catch (Throwable t) {
            Log.w(TAG, "stopForeground: " + t);
        }
    }

    private void acquireWakeLock() {
        if (wakeLock != null) {
            return;
        }
        try {
            PowerManager pm = (PowerManager) getSystemService(POWER_SERVICE);
            if (pm == null) {
                return;
            }
            wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "rustudio:mcp-tunnel");
            wakeLock.setReferenceCounted(false);
            wakeLock.acquire(WAKE_LOCK_TIMEOUT_MS);
            Log.i(TAG, "partial wake lock held");
        } catch (Throwable t) {
            Log.w(TAG, "wake lock: " + t);
        }
    }

    private void releaseWakeLock() {
        try {
            if (wakeLock != null && wakeLock.isHeld()) {
                wakeLock.release();
            }
        } catch (Throwable t) {
            Log.w(TAG, "wake lock release: " + t);
        }
        wakeLock = null;
    }
}
