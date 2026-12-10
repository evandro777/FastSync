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
    var pairs by mutableStateOf(listOf<Pair>())

    /** The login the Add page works with: signed in, no pair yet. `discardLogin` drops it when Add is left. */
    var adding by mutableStateOf<String?>(null)
    var page by mutableStateOf<Page>(Page.Main)
    var allFiles by mutableStateOf(false)
    var signingIn by mutableStateOf(false)

    /** The sign-in under way is the Add page's (not a pair's "Sign in again"). */
    var signingNew by mutableStateOf(false)

    /** The pair being synced, and where its run is. */
    var syncing by mutableStateOf<String?>(null)
    var progress by mutableStateOf<Progress?>(null)
    var cancelling by mutableStateOf(false)

    /**
     * Per pair: why its last run failed as a whole (a dead login, no network). Such a run writes no `scan` row, so
     * `lastRun` alone would still read "Up to date". Kept in memory only: it is gone after a restart, which then
     * shows the last finished run.
     */
    var failed by mutableStateOf(mapOf<String, String>())

    /** Per pair: the space of its Dropbox account (asked at most every 15 minutes) and who is signed in. */
    var spaces by mutableStateOf(mapOf<String, Space>())
    var users by mutableStateOf(mapOf<String, String>())
    private var spaceAt = 0L
    private var usersAt = 0L

    /** A pair signed in again: ask its space and user anew. */
    fun forget(id: String) {
        users = users - id
        spaces = spaces - id
        spaceAt = 0
        usersAt = 0
    }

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
        val ids = pairs.map { it.id }
        val spaceDue = now - spaceAt >= 15 * 60 * 1000
        // A user that could not be read (offline) is asked again after a minute, not on every refresh.
        val usersDue = now - usersAt >= 60 * 1000 && ids.any { it !in users }
        if (ids.isEmpty() || !(spaceDue || usersDue)) return
        if (spaceDue) spaceAt = now
        if (usersDue) usersAt = now
        // Both are hidden when they fail: a courtesy.
        val (s, u) = withContext(Dispatchers.IO) {
            val s = if (spaceDue) ids.mapNotNull { id -> runCatching { id to space(id) }.getOrNull() } else emptyList()
            val u = if (usersDue) {
                ids.filter { it !in users }.mapNotNull { id -> runCatching { id to accountName(id) }.getOrNull() }
            } else emptyList()
            s to u
        }
        spaces = spaces + s
        users = users + u.filter { it.second.isNotEmpty() }
    }
}

/** FastSync's own error kinds are translated; anything else is rclone's or the system's text, shown as it is. */
internal fun Throwable.text(context: Context): String = when (this) {
    is Failure.BackgroundRunning -> context.getString(R.string.err_background)
    is Failure.OutsideStorage -> context.getString(R.string.err_outside)
    is Failure.FolderInUse -> context.getString(R.string.err_in_use)
    is Failure.FolderNotEmpty -> context.getString(R.string.err_not_empty)
    is Failure.TickOne -> context.getString(R.string.err_tick_one)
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

/**
 * Signs in. `pairId` null = a new account for the Add page (`State.adding` is set when it is done); else a new login
 * for that pair, replacing the old one only when it works.
 */
internal fun signIn(context: Context, pairId: String?, clientId: String, clientSecret: String) =
    State.run(context, context.getString(R.string.busy_signing_in), service = true) {
        State.signingIn = true
        State.signingNew = pairId == null
        try {
            val id = clientId.ifBlank { null }
            val secret = clientSecret.ifBlank { null }
            val login = async(Dispatchers.IO) {
                if (pairId != null) {
                    relogin(pairId, id, secret)
                    null
                } else {
                    login(id, secret)
                }
            }
            while (login.isActive) {
                val url = withContext(Dispatchers.IO) { loginUrl() }
                if (url != null) {
                    context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
                    break
                }
                delay(300)
            }
            val added = login.await()
            if (added != null) State.adding = added else pairId?.let { State.forget(it) }
            State.refresh(context.filesDir.path)
            State.message = context.getString(R.string.signed_in)
        } finally {
            State.signingIn = false
            State.signingNew = false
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
