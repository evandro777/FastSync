package io.github.evandro777.fastsync

import android.Manifest
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.provider.DocumentsContract
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import java.text.DateFormat
import java.util.Date
import kotlinx.coroutines.*
import uniffi.fastsync_android.*

private sealed interface Page {
    data object Main : Page
    data object Add : Page
    data class Log(val pair: Pair) : Page
}

/** Lives as long as the process, so a login or sync survives the activity being recreated. */
private object State {
    val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)
    var busy by mutableStateOf("")
    var message by mutableStateOf("")
    var loggedIn by mutableStateOf(false)
    var pairs by mutableStateOf(listOf<Pair>())
    var page by mutableStateOf<Page>(Page.Main)

    /** The pair being synced, and where its run is. */
    var syncing by mutableStateOf<String?>(null)
    var progress by mutableStateOf<Progress?>(null)
    var cancelling by mutableStateOf(false)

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
                message = e.message ?: e.toString()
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
}

class MainActivity : ComponentActivity() {
    private var allFiles by mutableStateOf(false)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        State.run(this, "Starting") { State.refresh(filesDir.path) }
        setContent {
            MaterialTheme(if (isSystemInDarkTheme()) darkColorScheme() else lightColorScheme()) {
                Surface(Modifier.fillMaxSize()) {
                    Box(Modifier.safeDrawingPadding().padding(16.dp)) {
                        BackHandler(State.page != Page.Main) { State.page = Page.Main }
                        when (val page = State.page) {
                            Page.Main -> MainPage()
                            Page.Add -> AddPage()
                            is Page.Log -> LogPage(page.pair)
                        }
                    }
                }
            }
        }
    }

    override fun onResume() {
        super.onResume()
        allFiles = Environment.isExternalStorageManager()
        // A background run may have changed the cards. Not `State.run`, which clears the message.
        State.scope.launch {
            if (State.busy.isEmpty()) {
                runCatching { withContext(Dispatchers.IO) { pairs() } }.onSuccess { State.pairs = it }
            }
        }
    }

    @Composable
    private fun BackgroundSync() {
        var schedule by remember { mutableStateOf(Schedule.load(this)) }
        val notifications = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {}
        fun change(new: Schedule) {
            // Syncs run without it; only the problem notifications are lost.
            if (schedule.minutes == 0 && new.minutes != 0 && Build.VERSION.SDK_INT >= 33) {
                notifications.launch(Manifest.permission.POST_NOTIFICATIONS)
            }
            schedule = new
            new.apply(this)
        }
        Column {
            Text("Background sync", style = MaterialTheme.typography.titleMedium)
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                listOf(0 to "Off", 15 to "15 min", 60 to "1 hour", 360 to "6 hours").forEach { (minutes, name) ->
                    FilterChip(
                        selected = schedule.minutes == minutes,
                        onClick = { change(schedule.copy(minutes = minutes)) },
                        label = { Text(name) },
                    )
                }
            }
            if (schedule.minutes != 0) {
                Setting("Wi-Fi only", schedule.wifiOnly) { change(schedule.copy(wifiOnly = it)) }
                Setting("Only while charging", schedule.charging) { change(schedule.copy(charging = it)) }
            }
        }
    }

    @Composable
    private fun Setting(name: String, on: Boolean, change: (Boolean) -> Unit) {
        Row(
            Modifier.fillMaxWidth().toggleable(on, role = Role.Switch, onValueChange = change),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(name)
            Switch(checked = on, onCheckedChange = null, modifier = Modifier.padding(vertical = 8.dp))
        }
    }

    @Composable
    private fun MainPage() {
        val idle = State.busy.isEmpty()
        LazyColumn(verticalArrangement = Arrangement.spacedBy(12.dp)) {
            item { Text("FastSync", style = MaterialTheme.typography.headlineSmall) }
            item { Status() }
            if (!allFiles) {
                item {
                    Text("FastSync needs access to all files to sync folders.")
                    Button(onClick = {
                        val uri = Uri.parse("package:$packageName")
                        startActivity(Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, uri))
                    }) { Text("Allow access") }
                }
            }
            if (!State.loggedIn) {
                item {
                    Button(enabled = idle, onClick = { signIn() }) { Text("Sign in to Dropbox") }
                    if (State.busy == SIGNING_IN) {
                        OutlinedButton(onClick = {
                            State.scope.launch(Dispatchers.IO) { runCatching { cancelLogin() } }
                        }) { Text("Cancel sign-in") }
                    }
                }
                return@LazyColumn
            }
            if (State.pairs.isEmpty()) item { Text("No folders yet.") }
            items(State.pairs, key = { it.id }) { PairCard(it, idle) }
            item { Button(enabled = idle, onClick = { State.page = Page.Add }) { Text("Add folder pair") } }
            item { BackgroundSync() }
        }
    }

    /** What is running, and what the last action said. */
    @Composable
    private fun Status() {
        Column {
            if (State.busy.isNotEmpty()) {
                Text(State.busy)
                LinearProgressIndicator(Modifier.fillMaxWidth())
            }
            if (State.message.isNotEmpty()) Text(State.message)
        }
    }

    private fun signIn() = State.run(this, SIGNING_IN, service = true) {
        val login = async(Dispatchers.IO) { login() }
        while (login.isActive) {
            val url = withContext(Dispatchers.IO) { loginUrl() }
            if (url != null) {
                startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
                break
            }
            delay(300)
        }
        login.await()
        State.refresh(filesDir.path)
        State.message = "Signed in."
    }

    @Composable
    private fun PairCard(pair: Pair, idle: Boolean) {
        var removing by remember { mutableStateOf(false) }
        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(pair.local.removePrefix("$shared/"), style = MaterialTheme.typography.titleMedium)
                Text("Dropbox: ${pair.cloud}", style = MaterialTheme.typography.bodySmall)
                val last = pair.lastRun
                Text(
                    when {
                        last == null -> "Never synced"
                        last.errors == 0UL -> "Last sync: ${time(last.time)}"
                        else -> "Last sync: ${time(last.time)}, files failed: ${last.errors}"
                    },
                    style = MaterialTheme.typography.bodySmall,
                )
                val stop = pair.held
                if (State.syncing == pair.id) {
                    SyncProgress()
                } else if (stop != null) {
                    Text("Stopped: this would delete ${stop.deletes} of ${stop.known} files.")
                    stop.paths.forEach { Text(it, style = MaterialTheme.typography.bodySmall) }
                    Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                        OutlinedButton(enabled = idle && allFiles, onClick = { syncNow(pair, delete = false) }) {
                            Text("Restore")
                        }
                        Button(enabled = idle && allFiles, onClick = { syncNow(pair, delete = true) }) {
                            Text("Delete them")
                        }
                    }
                }
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (stop == null) {
                        Button(enabled = idle && allFiles, onClick = { syncNow(pair) }) { Text("Sync now") }
                    }
                    TextButton(onClick = { State.page = Page.Log(pair) }) { Text("Log") }
                    TextButton(enabled = idle, onClick = { removing = true }) { Text("Remove") }
                }
            }
        }
        if (removing) {
            AlertDialog(
                onDismissRequest = { removing = false },
                title = { Text("Remove this folder pair?") },
                text = { Text("The files stay on the phone and in Dropbox. They are only no longer synced.") },
                confirmButton = {
                    TextButton(onClick = {
                        removing = false
                        Alerts.clear(this, pair.id)
                        State.run(this, "Removing") {
                            try {
                                withContext(Dispatchers.IO) { removePair(pair.id) }
                            } finally {
                                State.refresh(filesDir.path)
                            }
                        }
                    }) { Text("Remove") }
                },
                dismissButton = { TextButton(onClick = { removing = false }) { Text("Cancel") } },
            )
        }
    }

    @Composable
    private fun SyncProgress() {
        val p = State.progress
        val what = when (p?.phase) {
            "cloud" -> "Listing Dropbox"
            "local" -> "Reading the phone folder"
            "compare" -> "Comparing"
            else -> "Syncing"
        }
        Text(if (p == null || p.total == 0UL) "$what…" else "$what: ${p.done} of ${p.total}")
        if (!p?.path.isNullOrEmpty()) Text(p.path, style = MaterialTheme.typography.bodySmall, maxLines = 1)
        OutlinedButton(enabled = !State.cancelling, onClick = {
            State.cancelling = true
            State.scope.launch(Dispatchers.IO) { cancelSync() }
        }) { Text(if (State.cancelling) "Cancelling…" else "Cancel") }
    }

    private fun syncNow(pair: Pair, delete: Boolean? = null) = State.run(this, "Syncing", service = true) {
        // Asked again at the moment of the run: without it, hidden files would read as deleted.
        check(Environment.isExternalStorageManager()) { "Access to all files is off." }
        State.syncing = pair.id
        State.progress = null
        State.cancelling = false
        Alerts.clear(this@MainActivity, pair.id)
        try {
            val run = async(Dispatchers.IO) {
                if (delete != null) resolve(pair.id, delete)
                sync(pair.id)
            }
            while (run.isActive) {
                delay(500)
                State.progress = withContext(Dispatchers.IO) { progress() }
            }
            val result = run.await()
            State.message = when (result) {
                is SyncResult.Done -> "Up to date."
                is SyncResult.Cancelled -> "Cancelled."
                is SyncResult.Stopped -> ""
                is SyncResult.Failed -> result.message
            }
        } finally {
            State.syncing = null
            State.refresh(filesDir.path)
        }
    }

    @Composable
    private fun AddPage() {
        var cloud by rememberSaveable { mutableStateOf("") }
        var local by rememberSaveable { mutableStateOf("") }
        var dirs by remember { mutableStateOf<List<String>?>(null) }
        var error by remember { mutableStateOf("") }
        LaunchedEffect(cloud) {
            dirs = null
            error = ""
            try {
                dirs = withContext(Dispatchers.IO) { listDirs(cloud) }
            } catch (e: Failure) {
                error = e.message ?: e.toString()
            }
        }
        // Back goes up one cloud folder before it leaves the page.
        BackHandler(cloud.isNotEmpty()) { cloud = cloud.substringBeforeLast('/', "") }
        val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
            if (uri != null) {
                val path = sharedPath(uri)
                if (path == null) State.message = "Choose a folder in the phone's own storage." else local = path
            }
        }
        val idle = State.busy.isEmpty()
        LazyColumn(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            item { Text("Add folder pair", style = MaterialTheme.typography.headlineSmall) }
            item { Status() }
            item {
                Text(if (local.isEmpty()) "No phone folder chosen (it must be empty)." else "Phone: $local")
                OutlinedButton(onClick = { State.message = ""; picker.launch(null) }) { Text("Choose phone folder") }
            }
            item {
                Text(if (cloud.isEmpty()) "Open the Dropbox folder to sync:" else "Dropbox: $cloud")
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Button(enabled = idle && allFiles && cloud.isNotEmpty() && local.isNotEmpty(), onClick = {
                        State.run(this@MainActivity, "Adding") {
                            withContext(Dispatchers.IO) { addPair(cloud, local) }
                            State.refresh(filesDir.path)
                            State.page = Page.Main
                        }
                    }) { Text("Sync this folder") }
                    TextButton(onClick = { State.page = Page.Main }) { Text("Cancel") }
                }
            }
            if (cloud.isNotEmpty()) item { FolderRow("..") { cloud = cloud.substringBeforeLast('/', "") } }
            val found = dirs
            if (error.isNotEmpty()) {
                item { Text(error) }
            } else if (found == null) {
                item { LinearProgressIndicator(Modifier.fillMaxWidth()) }
            } else if (found.isEmpty()) {
                item { Text("No folders in here.") }
            } else {
                items(found) { dir -> FolderRow(dir.substringAfterLast('/')) { cloud = dir } }
            }
        }
    }

    @Composable
    private fun FolderRow(name: String, open: () -> Unit) {
        Text(name, Modifier.fillMaxWidth().clickable(onClick = open).padding(vertical = 12.dp))
    }

    @Composable
    private fun LogPage(pair: Pair) {
        var lines by remember { mutableStateOf<List<LogLine>?>(null) }
        var error by remember { mutableStateOf("") }
        LaunchedEffect(pair.id) {
            try {
                lines = withContext(Dispatchers.IO) { log(pair.id) }
            } catch (e: Failure) {
                error = e.message ?: e.toString()
            }
        }
        LazyColumn(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            item {
                TextButton(onClick = { State.page = Page.Main }) { Text("Back") }
                Text("Log: ${pair.cloud}", style = MaterialTheme.typography.headlineSmall)
                if (error.isNotEmpty()) Text(error)
                if (lines?.isEmpty() == true) Text("Nothing yet.")
            }
            // `scan` rows are timings of each run, which the card's "Last sync" already shows.
            items(lines.orEmpty().filter { it.kind != "scan" }) { line ->
                Column {
                    Text("${time(line.time)}  ${logKind(line.kind)}", style = MaterialTheme.typography.labelMedium)
                    // For a stop, `path` is the guard rule that tripped and `message` lists the files.
                    Text(
                        when {
                            line.kind != "stopped" -> line.path
                            line.path.startsWith("folder:") -> "Every file in ${line.path.removePrefix("folder:")}"
                            else -> "Over half of the files"
                        },
                    )
                    if (line.kind == "error" || line.kind == "movedir" || line.kind == "stopped") {
                        Text(line.message, style = MaterialTheme.typography.bodySmall)
                    }
                }
            }
        }
    }

    private val shared: String get() = Environment.getExternalStorageDirectory().path

    /** The path of a folder picked in the phone's own storage; `null` for an SD card, a cloud app and the like. */
    private fun sharedPath(tree: Uri): String? {
        if (tree.authority != "com.android.externalstorage.documents") return null
        val id = DocumentsContract.getTreeDocumentId(tree)
        return if (id.startsWith("primary:")) "$shared/${id.removePrefix("primary:")}".trimEnd('/') else null
    }

    private fun time(seconds: Long): String =
        DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.SHORT).format(Date(seconds * 1000))

    private fun logKind(kind: String) = when (kind) {
        "up" -> "Uploaded"
        "down" -> "Downloaded"
        "trash" -> "Moved to trash"
        "delcloud" -> "Deleted in Dropbox"
        "conflict" -> "Conflict"
        "error" -> "Error"
        "stopped" -> "Stopped"
        "move" -> "Moved"
        "movedir" -> "Folder moved"
        else -> kind
    }

    private companion object {
        const val SIGNING_IN = "Waiting for the sign-in in your browser"
    }
}
