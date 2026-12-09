package io.github.evandro777.fastsync

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.text.format.Formatter
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import java.text.DateFormat
import java.util.Date
import kotlinx.coroutines.*
import uniffi.fastsync_android.*

internal sealed interface Page {
    data object Main : Page
    data object Add : Page
    data object Prefs : Page
    data class Log(val pair: Pair) : Page
    data class Edit(val id: String) : Page
    data class Folders(val id: String) : Page
    data class Trash(val id: String) : Page

    /** Where Back goes. */
    fun parent(): Page = when (this) {
        is Folders -> Edit(id)
        is Trash -> Edit(id)
        else -> Main
    }
}

/** Lives as long as the process, so a login or sync survives the activity being recreated. */
internal object State {
    val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)
    var busy by mutableStateOf("")
    var message by mutableStateOf("")
    var loggedIn by mutableStateOf(false)
    var pairs by mutableStateOf(listOf<Pair>())
    var page by mutableStateOf<Page>(Page.Main)
    var allFiles by mutableStateOf(false)
    var signingIn by mutableStateOf(false)

    /** The pair being synced, and where its run is. */
    var syncing by mutableStateOf<String?>(null)
    var progress by mutableStateOf<Progress?>(null)
    var cancelling by mutableStateOf(false)

    /** The Dropbox account's space, asked at most every 15 minutes. */
    var space by mutableStateOf<Space?>(null)
    private var spaceAt = 0L

    /** One job at a time, off the main thread. `service` keeps a long one alive in the background. */
    fun run(context: Context, what: String, service: Boolean = false, job: suspend CoroutineScope.() -> Unit) {
        if (busy.isNotEmpty()) return
        busy = what
        message = ""
        val app = context.applicationContext
        val intent = Intent(app, BusyService::class.java)
        if (service) app.startForegroundService(intent)
        scope.launch {
            try {
                job()
            } catch (e: Exception) {
                message = e.text(app)
            } finally {
                if (service) app.stopService(intent)
                busy = ""
            }
        }
    }

    suspend fun refresh(filesDir: String) {
        withContext(Dispatchers.IO) { init(filesDir) }
        loggedIn = withContext(Dispatchers.IO) { loggedIn() }
        pairs = withContext(Dispatchers.IO) { pairs() }
    }

    /** Without `run`: a background run may have changed the cards, and this must not clear the message. */
    fun refreshQuietly() {
        scope.launch {
            if (busy.isEmpty()) runCatching { withContext(Dispatchers.IO) { pairs() } }.onSuccess { pairs = it }
        }
    }

    suspend fun refreshSpace() {
        val now = System.currentTimeMillis()
        if (!loggedIn || now - spaceAt < 15 * 60 * 1000) return
        spaceAt = now
        // Hidden when it fails: the gauge is a courtesy.
        runCatching { withContext(Dispatchers.IO) { space() } }.onSuccess { space = it }
    }
}

/** FastSync's own error kinds are translated; anything else is rclone's or the system's text, shown as it is. */
internal fun Throwable.text(context: Context): String = when (this) {
    is Failure.BackgroundRunning -> context.getString(R.string.err_background)
    is Failure.OutsideStorage -> context.getString(R.string.err_outside)
    is Failure.FolderInUse -> context.getString(R.string.err_in_use)
    is Failure.FolderNotEmpty -> context.getString(R.string.err_not_empty)
    is Failure.NoCloudFolder -> context.getString(R.string.err_no_cloud_folder)
    is Failure.NameTaken -> context.getString(R.string.err_name_taken)
    is Failure.Paused -> context.getString(R.string.err_paused)
    is Failure.NoSuchPair -> context.getString(R.string.err_no_pair)
    is Failure.NotSaved -> context.getString(R.string.err_not_saved)
    is Failure.NeedsBothClientFields -> context.getString(R.string.err_both_fields)
    else -> message ?: toString()
}

internal fun time(seconds: Long): String =
    DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.SHORT).format(Date(seconds * 1000))

internal fun size(context: Context, bytes: ULong): String = Formatter.formatFileSize(context, bytes.toLong())

/** Signs in (`again` = a new login for the same account, replacing the old one only when it works). */
internal fun signIn(context: Context, again: Boolean, clientId: String, clientSecret: String) =
    State.run(context, context.getString(R.string.busy_signing_in), service = true) {
        State.signingIn = true
        try {
            val id = clientId.ifBlank { null }
            val secret = clientSecret.ifBlank { null }
            val login = async(Dispatchers.IO) { if (again) relogin(id, secret) else login(id, secret) }
            while (login.isActive) {
                val url = withContext(Dispatchers.IO) { loginUrl() }
                if (url != null) {
                    context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
                    break
                }
                delay(300)
            }
            login.await()
            State.refresh(context.filesDir.path)
            State.message = context.getString(R.string.signed_in)
        } finally {
            State.signingIn = false
        }
    }

/** Changes a pair's settings off the main thread, then reads the pairs again. */
internal fun change(context: Context, job: () -> Unit) =
    State.run(context, context.getString(R.string.busy_saving)) {
        try {
            withContext(Dispatchers.IO) { job() }
        } finally {
            State.refresh(context.filesDir.path)
        }
    }
