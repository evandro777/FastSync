package io.github.evandro777.fastsync

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.os.Environment
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import androidx.work.*
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread
import uniffi.fastsync_android.*

/** The user's choices for background sync. Off until they turn it on. */
data class Schedule(
    val minutes: Int = 0,
    val wifiOnly: Boolean = true,
    val charging: Boolean = false,
    val batteryNotLow: Boolean = true,
) {
    /** Saves and applies. WorkManager keeps the schedule across restarts and reboots. */
    fun apply(context: Context) {
        prefs(context).edit()
            .putInt("minutes", minutes)
            .putBoolean("wifiOnly", wifiOnly)
            .putBoolean("charging", charging)
            .putBoolean("batteryNotLow", batteryNotLow)
            .putInt("applied", APPLIED)
            .apply()
        val work = WorkManager.getInstance(context)
        if (minutes == 0) {
            work.cancelUniqueWork(WORK)
            return
        }
        val constraints = Constraints.Builder()
            .setRequiredNetworkType(if (wifiOnly) NetworkType.UNMETERED else NetworkType.CONNECTED)
            .setRequiresCharging(charging)
            .setRequiresBatteryNotLow(batteryNotLow)
            .build()
        val request = PeriodicWorkRequestBuilder<SyncWorker>(minutes.toLong(), TimeUnit.MINUTES)
            .setConstraints(constraints)
            .build()
        work.enqueueUniquePeriodicWork(WORK, ExistingPeriodicWorkPolicy.UPDATE, request)
    }

    companion object {
        private const val WORK = "sync"

        /** Bumped when the job's constraints change (2: "not on low battery"): a saved schedule is applied once more. */
        private const val APPLIED = 2

        private fun prefs(context: Context) = context.getSharedPreferences("schedule", Context.MODE_PRIVATE)

        /** At start: a schedule saved by an older version gets the new constraints without the user touching a setting. */
        fun reapply(context: Context) {
            val saved = load(context)
            if (saved.minutes != 0 && prefs(context).getInt("applied", 0) < APPLIED) saved.apply(context)
        }

        fun load(context: Context) = prefs(context).let {
            Schedule(
                it.getInt("minutes", 0),
                it.getBoolean("wifiOnly", true),
                it.getBoolean("charging", false),
                it.getBoolean("batteryNotLow", true),
            )
        }
    }
}

/** One notification per folder pair and kind (`tag`), so a newer one replaces the older. */
object Alerts {
    private const val ID = 2
    const val ACCESS = "access"

    /** `quiet` is for good news: its own channel, with no sound, that the user can turn off by itself. */
    fun show(context: Context, tag: String, title: String, text: String, quiet: Boolean = false) {
        val manager = context.getSystemService(NotificationManager::class.java)
        val channel = if (quiet) "synced" else "alerts"
        manager.createNotificationChannel(
            if (quiet) {
                NotificationChannel(channel, context.getString(R.string.ch_synced), NotificationManager.IMPORTANCE_LOW)
            } else {
                NotificationChannel(channel, context.getString(R.string.ch_alerts), NotificationManager.IMPORTANCE_DEFAULT)
            },
        )
        val open = PendingIntent.getActivity(
            context, 0, Intent(context, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        val notification = Notification.Builder(context, channel)
            .setContentTitle(title)
            .setContentText(text)
            .setStyle(Notification.BigTextStyle().bigText(text))
            .setSmallIcon(if (quiet) R.drawable.ic_tile else android.R.drawable.stat_notify_error)
            .setContentIntent(open)
            .setAutoCancel(true)
            // A failure that repeats every period must not make a sound every period.
            .setOnlyAlertOnce(true)
            .build()
        manager.notify(tag, ID, notification)
    }

    fun clear(context: Context, tag: String) =
        context.getSystemService(NotificationManager::class.java).cancel(tag, ID)

    /** Everything about one pair: its problems, its conflicts and its "synced" note. */
    fun clearPair(context: Context, id: String) {
        clear(context, id)
        clear(context, "$id-conflicts")
        clear(context, "$id-synced")
    }
}

/** The periodic sync. Android ends it after about 10 minutes: what is left goes in the next run. */
class SyncWorker(context: Context, params: WorkerParameters) : Worker(context, params) {
    // Always success: `retry` would add runs on top of the period.
    override fun doWork(): Result {
        val context = applicationContext
        try {
            // Without it files are hidden and would read as deleted.
            if (!Environment.isExternalStorageManager()) {
                Alerts.show(context, Alerts.ACCESS, context.getString(R.string.n_access_title), context.getString(R.string.n_access_text))
                return Result.success()
            }
            Alerts.clear(context, Alerts.ACCESS)
            init(context.filesDir.path)
            if (isStopped) return Result.success()
            for (run in syncAll()) {
                val folder = run.local.substringAfterLast('/')
                when (val result = run.result) {
                    is SyncResult.Done -> {
                        State.failed = State.failed - run.id
                        Alerts.clear(context, run.id)
                        if (run.changes > 0UL) {
                            val n = run.changes.toInt()
                            // Its own tag: a later problem and this must not replace each other.
                            Alerts.show(
                                context, "${run.id}-synced", context.getString(R.string.n_synced_title, folder),
                                context.resources.getQuantityString(R.plurals.changes, n, n), quiet = true,
                            )
                        }
                    }
                    is SyncResult.Stopped -> Alerts.show(
                        context, run.id, context.getString(R.string.n_stopped_title, folder), context.getString(R.string.n_stopped_text),
                    )
                    is SyncResult.Failed -> {
                        State.failed = State.failed + (run.id to result.message)
                        Alerts.show(context, run.id, context.getString(R.string.n_failed_title, folder), result.message)
                    }
                    is SyncResult.Cancelled -> {}
                }
                if (run.conflicts > 0UL) {
                    val n = run.conflicts.toInt()
                    Alerts.show(
                        context, "${run.id}-conflicts", context.resources.getQuantityString(R.plurals.n_conflict_title, n, folder, n),
                        context.getString(R.string.n_conflict_text),
                    )
                }
            }
        } catch (e: Exception) {
            Alerts.show(context, "worker", context.getString(R.string.n_worker_failed), e.text(context))
            return Result.success()
        }
        Alerts.clear(context, "worker")
        return Result.success()
    }

    // `cancelBackgroundSync` talks to rclone: not on whatever thread calls this. It stops only a background run:
    // Android also stops a worker that never got to run, and that must not cancel the user's Sync now.
    override fun onStopped() {
        thread { runCatching { cancelBackgroundSync() } }
    }
}

/** The "Sync now" tile of Quick Settings: one run of every pair that is not paused, whatever the schedule says. */
class SyncTile : TileService() {
    override fun onStartListening() {
        qsTile?.apply {
            state = Tile.STATE_INACTIVE
            updateTile()
        }
    }

    override fun onClick() {
        val request = OneTimeWorkRequestBuilder<SyncWorker>()
            .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build())
            .build()
        WorkManager.getInstance(this).enqueueUniqueWork("sync-now", ExistingWorkPolicy.KEEP, request)
    }
}
