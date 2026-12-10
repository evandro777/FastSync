package io.github.evandro777.fastsync

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Environment
import android.provider.Settings
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.*
import uniffi.fastsync_android.*

@Composable
internal fun MainPage() {
    val context = LocalContext.current
    val idle = State.busy.isEmpty()
    // Space and user are asked again when a run ends or the pairs change.
    // Launched on the process scope: the effect restarts when `idle` flips, which would drop an answer on its way.
    LaunchedEffect(State.pairs.map { it.id }, idle) { State.scope.launch { State.refreshSpace() } }
    LazyColumn(verticalArrangement = Arrangement.spacedBy(12.dp)) {
        item {
            Row(Modifier.fillMaxWidth(), Arrangement.SpaceBetween, Alignment.CenterVertically) {
                Text("FastSync", style = MaterialTheme.typography.headlineSmall)
                TextButton(onClick = { State.page = Page.Prefs }) { Text(stringResource(R.string.settings)) }
            }
        }
        item { StatusLines() }
        if (!State.allFiles) {
            item {
                Text(stringResource(R.string.need_files_access))
                Button(onClick = {
                    val uri = Uri.parse("package:${context.packageName}")
                    context.startActivity(Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, uri))
                }) { Text(stringResource(R.string.allow_access)) }
            }
        }
        // Not while the first load is still running: the list would claim there is nothing before it is read.
        if (State.pairs.isEmpty() && idle) item { Text(stringResource(R.string.no_folders)) }
        items(State.pairs, key = { it.id }) { PairCard(it, idle) }
        item { Button(enabled = idle, onClick = { State.page = Page.Add }) { Text(stringResource(R.string.add_pair)) } }
    }
}

/** What is running, and what the last action said. */
@Composable
internal fun StatusLines() {
    Column {
        if (State.busy.isNotEmpty()) {
            Text(State.busy)
            LinearProgressIndicator(Modifier.fillMaxWidth())
        }
        if (State.message.isNotEmpty()) Text(State.message)
    }
}

/** The client ID and secret of the user's own Dropbox app. */
@Composable
internal fun ClientFields(id: String, secret: String, onId: (String) -> Unit, onSecret: (String) -> Unit) {
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedTextField(
            id, onId, label = { Text(stringResource(R.string.client_id)) }, singleLine = true,
            modifier = Modifier.fillMaxWidth(),
        )
        OutlinedTextField(
            secret, onSecret, label = { Text(stringResource(R.string.client_secret)) }, singleLine = true,
            visualTransformation = PasswordVisualTransformation(), modifier = Modifier.fillMaxWidth(),
        )
        Text(stringResource(R.string.own_client_help), style = MaterialTheme.typography.bodySmall)
    }
}

/** Signs in a new Dropbox account: the first step of Add. */
@Composable
internal fun SignInBlock(idle: Boolean) {
    val context = LocalContext.current
    var own by rememberSaveable { mutableStateOf(false) }
    var id by rememberSaveable { mutableStateOf("") }
    var secret by rememberSaveable { mutableStateOf("") }
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        // The whole row toggles, so TalkBack reads the label with the box and a tap on the words works.
        Row(Modifier.toggleable(own, role = Role.Checkbox, onValueChange = { own = it }), verticalAlignment = Alignment.CenterVertically) {
            Checkbox(checked = own, onCheckedChange = null)
            Text(stringResource(R.string.own_client))
        }
        if (own) ClientFields(id, secret, { id = it }, { secret = it })
        Button(enabled = idle, onClick = {
            signIn(context, null, if (own) id else "", if (own) secret else "")
        }) { Text(stringResource(R.string.sign_in)) }
        if (State.signingIn) {
            OutlinedButton(onClick = {
                State.scope.launch(Dispatchers.IO) { runCatching { cancelLogin() } }
            }) { Text(stringResource(R.string.cancel_sign_in)) }
        }
    }
}

/** The state colours of the desktop's cards (green, blue, amber), also used for the space gauge. Readable on both themes. */
private object Status {
    val ok = Color(0xFF2E9E57)
    val busy = Color(0xFF3B82F6)
    val warning = Color(0xFFFFA000)
}

/** The dot and word of a card's state, as on the desktop. A word as well as a colour, so it never relies on colour alone. */
@Composable
private fun StatusLine(pair: Pair) {
    val syncing = State.syncing == pair.id
    val last = pair.lastRun
    val (text, color) = when {
        syncing -> stringResource(R.string.status_syncing) to Status.busy
        pair.held != null -> stringResource(R.string.k_stopped) to Status.warning
        pair.paused -> stringResource(R.string.paused) to MaterialTheme.colorScheme.onSurfaceVariant
        pair.id in State.failed || (last != null && last.errors > 0UL) ->
            stringResource(R.string.status_attention) to MaterialTheme.colorScheme.error
        last == null -> stringResource(R.string.never_synced) to MaterialTheme.colorScheme.onSurfaceVariant
        else -> stringResource(R.string.status_up_to_date) to Status.ok
    }
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Box(Modifier.size(8.dp).background(color, CircleShape))
        // Amber and green are too pale as text on a light surface: the dot carries the colour, the word stays readable.
        val word = if (color == MaterialTheme.colorScheme.error) color else MaterialTheme.colorScheme.onSurface
        Text(text, color = word, style = MaterialTheme.typography.labelLarge)
    }
}

/** The space of a pair's Dropbox account. Amber from 80%, red from 95%. */
@Composable
private fun SpaceGauge(space: Space) {
    val context = LocalContext.current
    val total = space.total
    if (total == null || total == 0UL) {
        Text(stringResource(R.string.space_used_only, size(context, space.used)), style = MaterialTheme.typography.bodySmall)
        return
    }
    val percent = (space.used.toDouble() / total.toDouble() * 100).toInt().coerceIn(0, 100)
    val color = when {
        percent >= 95 -> MaterialTheme.colorScheme.error
        percent >= 80 -> Status.warning
        else -> MaterialTheme.colorScheme.primary
    }
    val label = stringResource(R.string.space_used, size(context, space.used), size(context, total), percent)
    val flag = when {
        percent >= 100 -> " · " + stringResource(R.string.space_full)
        percent >= 80 -> " · " + stringResource(R.string.space_almost_full)
        else -> ""
    }
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(label + flag, style = MaterialTheme.typography.bodySmall)
        LinearProgressIndicator(progress = { percent / 100f }, color = color, modifier = Modifier.fillMaxWidth())
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun PairCard(pair: Pair, idle: Boolean) {
    val context = LocalContext.current
    val ready = idle && State.allFiles
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(pair.local.removePrefix("${Environment.getExternalStorageDirectory().path}/"), style = MaterialTheme.typography.titleMedium)
            StatusLine(pair)
            // The raw message from rclone or the system, as on the desktop card.
            State.failed[pair.id]?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.error) }
            Text(
                if (pair.cloud.isEmpty()) stringResource(R.string.whole_dropbox) else stringResource(R.string.dropbox_folder, pair.cloud),
                style = MaterialTheme.typography.bodySmall,
            )
            // Which Dropbox account this card is (raw text from Dropbox), and its space.
            State.users[pair.id]?.let { Text(it, style = MaterialTheme.typography.bodySmall, maxLines = 1, overflow = TextOverflow.Ellipsis) }
            State.spaces[pair.id]?.let { SpaceGauge(it) }
            val tags = listOfNotNull(
                if (pair.downloadOnly) stringResource(R.string.download_only) else null,
                if (pair.includeOnly) stringResource(R.string.include_only_tag) else null,
            )
            if (tags.isNotEmpty()) Text(tags.joinToString(" · "), style = MaterialTheme.typography.labelMedium)
            val last = pair.lastRun
            // "Never synced" is already the status word above.
            if (last != null) {
                Text(
                    if (last.errors == 0UL) stringResource(R.string.last_sync, time(last.time))
                    else stringResource(R.string.last_sync_errors, time(last.time), last.errors.toInt()),
                    style = MaterialTheme.typography.bodySmall,
                )
            }
            val stop = pair.held
            if (State.syncing == pair.id) {
                SyncProgress()
            } else if (stop != null) {
                Text(stringResource(R.string.stopped, stop.deletes.toInt(), stop.known.toInt()))
                stop.paths.forEach { Text(it, style = MaterialTheme.typography.bodySmall) }
                // A download-only pair cannot restore: the cloud is the truth, and the answer would never be recorded.
                if (pair.downloadOnly) Text(stringResource(R.string.stopped_download_only), style = MaterialTheme.typography.bodySmall)
                // A paused pair refuses to sync: an answer would be saved and then fail. Resume first.
                Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                    // Restore (the safe answer) is the filled button, as on the desktop; deleting is the outlined one.
                    OutlinedButton(
                        enabled = ready && !pair.paused,
                        colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.error),
                        onClick = { syncNow(context, pair, delete = true) },
                    ) { Text(stringResource(R.string.delete_them)) }
                    if (!pair.downloadOnly) {
                        Button(enabled = ready && !pair.paused, onClick = { syncNow(context, pair, delete = false) }) {
                            Text(stringResource(R.string.restore))
                        }
                    }
                }
            }
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                if (pair.paused) {
                    Button(enabled = idle, onClick = { change(context) { setPaused(pair.id, false) } }) {
                        Text(stringResource(R.string.resume))
                    }
                } else if (stop == null) {
                    Button(enabled = ready, onClick = { syncNow(context, pair) }) { Text(stringResource(R.string.sync_now)) }
                }
                TextButton(onClick = { State.page = Page.Log(pair) }) { Text(stringResource(R.string.log)) }
                TextButton(onClick = { State.page = Page.Edit(pair.id) }) { Text(stringResource(R.string.edit)) }
            }
        }
    }
}

@Composable
private fun SyncProgress() {
    val p = State.progress
    val what = stringResource(
        when (p?.phase) {
            "cloud" -> R.string.p_cloud
            "local" -> R.string.p_local
            "compare" -> R.string.p_compare
            else -> R.string.busy_syncing
        },
    )
    val speed = if (p != null && p.speed > 0UL) " · " + stringResource(R.string.speed, size(LocalContext.current, p.speed)) else ""
    Text(
        (if (p == null || p.total == 0UL) stringResource(R.string.progress_wait, what)
        else stringResource(R.string.progress_count, what, p.done.toInt(), p.total.toInt())) + speed,
    )
    // Finished files over all of them; no bar of its own until the run has planned something.
    if (p != null && p.total > 0UL) {
        LinearProgressIndicator(progress = { (p.done.toFloat() / p.total.toFloat()).coerceIn(0f, 1f) }, modifier = Modifier.fillMaxWidth())
    } else {
        LinearProgressIndicator(Modifier.fillMaxWidth())
    }
    if (!p?.path.isNullOrEmpty()) Text(p.path, style = MaterialTheme.typography.bodySmall, maxLines = 1)
    OutlinedButton(enabled = !State.cancelling, onClick = {
        State.cancelling = true
        State.scope.launch(Dispatchers.IO) { cancelSync() }
    }) { Text(stringResource(if (State.cancelling) R.string.cancelling else R.string.cancel)) }
}

internal fun syncNow(context: Context, pair: Pair, delete: Boolean? = null) =
    State.run(context, context.getString(R.string.busy_syncing), service = true) { runSync(context, pair.id, delete) }

/** The body of a manual sync, inside a `State.run` job (Add runs it too, right after saving the pair). */
internal suspend fun CoroutineScope.runSync(context: Context, id: String, delete: Boolean? = null) {
        // Asked again at the moment of the run: without it, hidden files would read as deleted.
        check(Environment.isExternalStorageManager()) { context.getString(R.string.access_off) }
        State.syncing = id
        State.progress = null
        State.cancelling = false
        Alerts.clearPair(context, id)
        try {
            val run = async(Dispatchers.IO) {
                if (delete != null) resolve(id, delete)
                sync(id)
            }
            while (run.isActive) {
                delay(500)
                State.progress = withContext(Dispatchers.IO) { progress() }
            }
            val done = run.await()
            State.message = when (val result = done.result) {
                is SyncResult.Done -> {
                    val extra = listOfNotNull(
                        if (done.changes > 0UL) context.resources.getQuantityString(R.plurals.changes, done.changes.toInt(), done.changes.toInt()) else null,
                        if (done.conflicts > 0UL) context.resources.getQuantityString(R.plurals.conflicts, done.conflicts.toInt(), done.conflicts.toInt()) else null,
                    )
                    context.getString(R.string.result_done) + if (extra.isEmpty()) "" else " " + extra.joinToString(", ") + "."
                }
                is SyncResult.Cancelled -> context.getString(R.string.result_cancelled)
                is SyncResult.Stopped -> ""
                is SyncResult.Failed -> result.message
            }
            State.failed = when (val result = done.result) {
                is SyncResult.Failed -> State.failed + (id to result.message)
                is SyncResult.Done, is SyncResult.Stopped -> State.failed - id
                is SyncResult.Cancelled -> State.failed
            }
        } finally {
            State.syncing = null
            State.refresh(context.filesDir.path)
        }
    }
