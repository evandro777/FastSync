package io.github.evandro777.fastsync

import android.app.Application
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.IBinder
import android.system.Os
import java.io.File

class App : Application() {
    override fun onCreate() {
        super.onCreate()
        // Before any thread or the Rust library: rclone and Rust would otherwise want /data/local/tmp.
        Os.setenv("FASTSYNC_RCLONE", File(applicationInfo.nativeLibraryDir, "librclone.so").path, true)
        Os.setenv("HOME", filesDir.path, true)
        Os.setenv("XDG_CONFIG_HOME", filesDir.path, true)
        Os.setenv("XDG_CACHE_HOME", cacheDir.path, true)
        Os.setenv("TMPDIR", cacheDir.path, true)
    }
}

/** Keeps the process (and its rclone) from being frozen while a login waits for the browser or a sync runs. */
class BusyService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        getSystemService(NotificationManager::class.java)
            .createNotificationChannel(
                NotificationChannel(CHANNEL, getString(R.string.busy_syncing), NotificationManager.IMPORTANCE_LOW),
            )
        val notification = Notification.Builder(this, CHANNEL)
            .setContentTitle(getString(R.string.busy_title))
            .setSmallIcon(android.R.drawable.stat_notify_sync)
            .build()
        startForeground(1, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        return START_NOT_STICKY
    }

    // Android 15 ends a `dataSync` service after 6 hours a day.
    override fun onTimeout(startId: Int, fgsType: Int) = stopSelf()

    private companion object {
        const val CHANNEL = "busy"
    }
}
