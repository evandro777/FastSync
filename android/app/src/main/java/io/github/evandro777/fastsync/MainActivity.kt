package io.github.evandro777.fastsync

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.os.Environment
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.*
import uniffi.fastsync_android.*

/** Lives as long as the process, so a login or sync survives the activity being recreated. */
private object State {
    val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)
    var busy by mutableStateOf("")
    var message by mutableStateOf("")
    var loggedIn by mutableStateOf(false)
    var dirs by mutableStateOf(listOf<String>())
    var pairs by mutableStateOf(listOf<Pair>())
    var stopped by mutableStateOf<kotlin.Pair<String, SyncResult.Stopped>?>(null)

    /** One job at a time, off the main thread, with the foreground service up. */
    fun run(context: Context, what: String, job: suspend CoroutineScope.() -> Unit) {
        if (busy.isNotEmpty()) return
        busy = what
        message = ""
        val app = context.applicationContext
        val service = Intent(app, BusyService::class.java)
        app.startForegroundService(service)
        scope.launch {
            try {
                job()
            } catch (e: Exception) {
                message = e.message ?: e.toString()
            } finally {
                app.stopService(service)
                busy = ""
            }
        }
    }

    suspend fun refresh(filesDir: String) {
        withContext(Dispatchers.IO) { init(filesDir) }
        loggedIn = withContext(Dispatchers.IO) { loggedIn() }
        if (loggedIn) dirs = withContext(Dispatchers.IO) { listDirs("") }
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
                Surface(Modifier.fillMaxSize()) { Screen() }
            }
        }
    }

    override fun onResume() {
        super.onResume()
        allFiles = Environment.isExternalStorageManager()
    }

    @Composable
    private fun Screen() {
        val idle = State.busy.isEmpty()
        Column(
            Modifier.safeDrawingPadding().verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text("FastSync (test build)", style = MaterialTheme.typography.headlineSmall)
            if (!idle) {
                Text(State.busy)
                LinearProgressIndicator(Modifier.fillMaxWidth())
            }
            if (State.message.isNotEmpty()) Text(State.message)

            if (!allFiles) {
                Text("FastSync needs access to all files to sync folders.")
                Button(onClick = {
                    val uri = Uri.parse("package:$packageName")
                    startActivity(Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, uri))
                }) { Text("Allow access") }
            }

            if (!State.loggedIn) {
                Button(enabled = idle, onClick = { signIn() }) { Text("Sign in to Dropbox") }
                if (State.busy == SIGNING_IN) {
                    OutlinedButton(onClick = {
                        State.scope.launch(Dispatchers.IO) { runCatching { cancelLogin() } }
                    }) { Text("Cancel sign-in") }
                }
                return@Column
            }

            if (State.pairs.isEmpty()) AddPair(idle)
            State.pairs.forEach { PairCard(it, idle) }
        }
    }

    private fun signIn() = State.run(this, SIGNING_IN) {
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
    private fun AddPair(idle: Boolean) {
        var cloud by remember { mutableStateOf("") }
        var local by remember { mutableStateOf("${Environment.getExternalStorageDirectory()}/FastSyncTest") }
        Text("Cloud folder to sync", style = MaterialTheme.typography.titleMedium)
        State.dirs.forEach { dir ->
            Row {
                RadioButton(selected = cloud == dir, onClick = { cloud = dir })
                Text(dir, Modifier.padding(top = 12.dp))
            }
        }
        OutlinedTextField(local, { local = it }, label = { Text("Phone folder (new or empty)") }, modifier = Modifier.fillMaxWidth())
        Button(enabled = idle && allFiles && cloud.isNotEmpty(), onClick = {
            State.run(this, "Adding") {
                withContext(Dispatchers.IO) { addPair(cloud, local) }
                State.refresh(filesDir.path)
            }
        }) { Text("Add folder pair") }
    }

    @Composable
    private fun PairCard(pair: Pair, idle: Boolean) {
        Text(pair.local, style = MaterialTheme.typography.titleMedium)
        val stop = State.stopped?.takeIf { it.first == pair.id }?.second
        if (stop == null) {
            Button(enabled = idle && allFiles, onClick = { syncNow(pair.id) }) { Text("Sync now") }
            return
        }
        Text("Stopped: this would delete ${stop.deletes} of ${stop.known} files.")
        stop.paths.forEach { Text(it, style = MaterialTheme.typography.bodySmall) }
        Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
            OutlinedButton(enabled = idle && allFiles, onClick = { syncNow(pair.id, delete = false) }) { Text("Restore") }
            Button(enabled = idle && allFiles, onClick = { syncNow(pair.id, delete = true) }) { Text("Delete them") }
        }
    }

    private fun syncNow(id: String, delete: Boolean? = null) = State.run(this, "Syncing") {
        // Asked again at the moment of the run: without it, hidden files would read as deleted.
        check(Environment.isExternalStorageManager()) { "Access to all files is off." }
        val result = withContext(Dispatchers.IO) {
            if (delete != null) resolve(id, delete)
            sync(id)
        }
        State.stopped = (result as? SyncResult.Stopped)?.let { id to it }
        State.message = when (result) {
            is SyncResult.Done -> "Up to date."
            is SyncResult.Cancelled -> "Cancelled."
            is SyncResult.Stopped -> ""
            is SyncResult.Failed -> result.message
        }
    }

    private companion object {
        const val SIGNING_IN = "Waiting for the sign-in in your browser"
    }
}
