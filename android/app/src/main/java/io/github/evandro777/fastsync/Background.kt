package io.github.evandro777.fastsync

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.os.Environment
import androidx.work.*
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread
import uniffi.fastsync_android.*

/** The user's choices for background sync. Off until they turn it on. */
data class Schedule(val minutes: Int = 0, val wifiOnly: Boolean = true, val charging: Boolean = false) {
    /** Saves and applies. WorkManager keeps the schedule across restarts and reboots. */
    fun apply(context: Context) {
        prefs(context).edit()
            .putInt("minutes", minutes)
            .putBoolean("wifiOnly", wifiOnly)
            .putBoolean("charging", charging)
            .apply()
        val work = WorkManager.getInstance(context)
        if (minutes == 0) {
            work.cancelUniqueWork(WORK)
            return
        }
        val constraints = Constraints.Builder()
            .setRequiredNetworkType(if (wifiOnly) NetworkType.UNMETERED else NetworkType.CONNECTED)
            .setRequiresCharging(charging)
            .build()
        val request = PeriodicWorkRequestBuilder<SyncWorker>(minutes.toLong(), TimeUnit.MINUTES)
            .setConstraints(constraints)
            .build()
        work.enqueueUniquePeriodicWork(WORK, ExistingPeriodicWorkPolicy.UPDATE, request)
    }

    companion object {
        private const val WORK = "sync"

        private fun prefs(context: Context) = context.getSharedPreferences("schedule", Context.MODE_PRIVATE)

        fun load(context: Context) = prefs(context).let {
            Schedule(it.getInt("minutes", 0), it.getBoolean("wifiOnly", true), it.getBoolean("charging", false))
        }
    }
}

/** One notification per folder pair (`tag` = its id), so a newer one replaces it. */
object Alerts {
    private const val ID = 2
    const val ACCESS = "access"

    /** `quiet` is for good news: its own channel, with no sound, that the user can turn off by itself. */
    fun show(context: Context, tag: String, title: String, text: String, quiet: Boolean = false) {
        val manager = context.getSystemService(NotificationManager::class.java)
        val channel = if (quiet) "synced" else "alerts"
        manager.createNotificationChannel(
            if (quiet) {
                NotificationChannel(channel, "Synced files", NotificationManager.IMPORTANCE_LOW)
            } else {
                NotificationChannel(channel, "Sync problems", NotificationManager.IMPORTANCE_DEFAULT)
            },
        )
        val open = PendingIntent.getActivity(
            context, 0, Intent(context, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        val notification = Notification.Builder(context, channel)
            .setContentTitle(title)
            .setContentText(text)
            .setStyle(Notification.BigTextStyle().bigText(text))
            .setSmallIcon(if (quiet) android.R.drawable.stat_notify_sync else android.R.drawable.stat_notify_error)
            .setContentIntent(open)
            .setAutoCancel(true)
            // A failure that repeats every period must not make a sound every period.
            .setOnlyAlertOnce(true)
            .build()
        manager.notify(tag, ID, notification)
    }

    fun clear(context: Context, tag: String) =
        context.getSystemService(NotificationManager::class.java).cancel(tag, ID)
}

/** The periodic sync. Android ends it after about 10 minutes: what is left goes in the next run. */
class SyncWorker(context: Context, params: WorkerParameters) : Worker(context, params) {
    // Always success: `retry` would add runs on top of the period.
    override fun doWork(): Result {
        val context = applicationContext
        try {
            // Without it files are hidden and would read as deleted.
            if (!Environment.isExternalStorageManager()) {
                Alerts.show(context, Alerts.ACCESS, "Sync is off", "FastSync no longer has access to all files.")
                return Result.success()
            }
            Alerts.clear(context, Alerts.ACCESS)
            init(context.filesDir.path)
            if (isStopped) return Result.success()
            for (run in syncAll()) {
                val folder = run.local.substringAfterLast('/')
                when (val result = run.result) {
                    is SyncResult.Done -> {
                        Alerts.clear(context, run.id)
                        if (run.changes > 0UL) {
                            val what = if (run.changes == 1UL) "1 file changed" else "${run.changes} files changed"
                            // Its own tag: a later problem and this must not replace each other.
                            Alerts.show(context, "${run.id}-synced", "$folder synced", what, quiet = true)
                        }
                    }
                    is SyncResult.Stopped ->
                        Alerts.show(context, run.id, "$folder: deletion stopped", "Open FastSync to delete or restore.")
                    is SyncResult.Failed -> Alerts.show(context, run.id, "$folder: sync failed", result.message)
                    is SyncResult.Cancelled -> {}
                }
            }
        } catch (e: Exception) {
            Alerts.show(context, "worker", "Sync failed", e.message ?: e.toString())
            return Result.success()
        }
        Alerts.clear(context, "worker")
        return Result.success()
    }

    // `cancelSync` talks to rclone: not on whatever thread calls this.
    override fun onStopped() {
        thread { runCatching { cancelSync() } }
    }
}
