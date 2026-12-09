package io.github.evandro777.fastsync

import android.Manifest
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.DocumentsContract
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.*
import uniffi.fastsync_android.*

@Composable
private fun Confirm(title: String, text: String, confirm: String, onConfirm: () -> Unit, onDismiss: () -> Unit) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(title) },
        text = { Text(text) },
        confirmButton = { TextButton(onClick = { onDismiss(); onConfirm() }) { Text(confirm) } },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.cancel)) } },
    )
}

@Composable
private fun SwitchRow(name: String, help: String?, on: Boolean, enabled: Boolean = true, change: (Boolean) -> Unit) {
    Column {
        Row(
            Modifier.fillMaxWidth().toggleable(on, enabled, Role.Switch, onValueChange = change),
            Arrangement.SpaceBetween,
            Alignment.CenterVertically,
        ) {
            Text(name)
            Switch(checked = on, onCheckedChange = null, enabled = enabled, modifier = Modifier.padding(vertical = 8.dp))
        }
        if (help != null) Text(help, style = MaterialTheme.typography.bodySmall)
    }
}

@Composable
private fun Header(title: String) {
    TextButton(onClick = { State.page = State.page.parent() }) { Text(stringResource(R.string.back)) }
    Text(title, style = MaterialTheme.typography.headlineSmall)
}

/** The path of a folder picked in the phone's own storage; `null` for an SD card, a cloud app and the like. */
private fun sharedPath(tree: Uri): String? {
    if (tree.authority != "com.android.externalstorage.documents") return null
    val id = DocumentsContract.getTreeDocumentId(tree)
    val shared = Environment.getExternalStorageDirectory().path
    return if (id.startsWith("primary:")) "$shared/${id.removePrefix("primary:")}".trimEnd('/') else null
}

@Composable
internal fun AddPage() {
    val context = LocalContext.current
    var cloud by rememberSaveable { mutableStateOf("") }
    var local by rememberSaveable { mutableStateOf("") }
    var downloadOnly by rememberSaveable { mutableStateOf(false) }
    var dirs by remember { mutableStateOf<List<String>?>(null) }
    var error by remember { mutableStateOf("") }
    LaunchedEffect(cloud) {
        dirs = null
        error = ""
        try {
            dirs = withContext(Dispatchers.IO) { listDirs(cloud) }
        } catch (e: Failure) {
            error = e.text(context)
        }
    }
    // Back goes up one cloud folder before it leaves the page.
    BackHandler(cloud.isNotEmpty()) { cloud = cloud.substringBeforeLast('/', "") }
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        if (uri != null) {
            val path = sharedPath(uri)
            if (path == null) State.message = context.getString(R.string.phone_outside) else local = path
        }
    }
    val idle = State.busy.isEmpty()
    LazyColumn(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        item { Header(stringResource(R.string.add_pair)) }
        item { StatusLines() }
        item {
            Text(if (local.isEmpty()) stringResource(R.string.phone_none) else stringResource(R.string.phone_chosen, local))
            OutlinedButton(onClick = { State.message = ""; picker.launch(null) }) { Text(stringResource(R.string.choose_phone)) }
        }
        item { SwitchRow(stringResource(R.string.add_download_only), null, downloadOnly) { downloadOnly = it } }
        item {
            Text(if (cloud.isEmpty()) stringResource(R.string.cloud_open) else stringResource(R.string.dropbox_folder, cloud))
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(enabled = idle && State.allFiles && cloud.isNotEmpty() && local.isNotEmpty(), onClick = {
                    State.run(context, context.getString(R.string.busy_adding)) {
                        withContext(Dispatchers.IO) { addPair(cloud, local, downloadOnly) }
                        State.refresh(context.filesDir.path)
                        State.page = Page.Main
                    }
                }) { Text(stringResource(R.string.sync_this)) }
            }
        }
        if (cloud.isNotEmpty()) item { FolderRow("..") { cloud = cloud.substringBeforeLast('/', "") } }
        val found = dirs
        if (error.isNotEmpty()) {
            item { Text(error) }
        } else if (found == null) {
            item { LinearProgressIndicator(Modifier.fillMaxWidth()) }
        } else if (found.isEmpty()) {
            item { Text(stringResource(R.string.no_subfolders)) }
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
private fun logKind(kind: String): String = when (kind) {
    "up" -> stringResource(R.string.k_up)
    "down" -> stringResource(R.string.k_down)
    "trash" -> stringResource(R.string.k_trash)
    "delcloud" -> stringResource(R.string.k_delcloud)
    "conflict" -> stringResource(R.string.k_conflict)
    "error" -> stringResource(R.string.k_error)
    "stopped" -> stringResource(R.string.k_stopped)
    "move" -> stringResource(R.string.k_move)
    "movedir" -> stringResource(R.string.k_movedir)
    else -> kind
}

@Composable
internal fun LogPage(pair: Pair) {
    val context = LocalContext.current
    var lines by remember { mutableStateOf<List<LogLine>?>(null) }
    var error by remember { mutableStateOf("") }
    LaunchedEffect(pair.id) {
        try {
            lines = withContext(Dispatchers.IO) { log(pair.id) }
        } catch (e: Failure) {
            error = e.text(context)
        }
    }
    LazyColumn(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        item {
            Header(stringResource(R.string.log_title, pair.cloud))
            if (error.isNotEmpty()) Text(error)
            if (lines?.isEmpty() == true) Text(stringResource(R.string.log_empty))
        }
        // `scan` rows are timings of each run, which the card's "Last sync" already shows.
        items(lines.orEmpty().filter { it.kind != "scan" }) { line ->
            Column {
                Text("${time(line.time)}  ${logKind(line.kind)}", style = MaterialTheme.typography.labelMedium)
                // For a stop, `path` is the guard rule that tripped and `message` lists the files.
                Text(
                    when {
                        line.kind != "stopped" -> line.path
                        line.path.startsWith("folder:") -> stringResource(R.string.stop_folder, line.path.removePrefix("folder:"))
                        else -> stringResource(R.string.stop_share)
                    },
                )
                if (line.kind == "error" || line.kind == "movedir" || line.kind == "stopped") {
                    Text(line.message, style = MaterialTheme.typography.bodySmall)
                }
            }
        }
    }
}

@Composable
internal fun EditPage(id: String) {
    val context = LocalContext.current
    val pair = State.pairs.find { it.id == id }
    if (pair == null) {
        LaunchedEffect(Unit) { State.page = Page.Main }
        return
    }
    var confirmDownloadOnly by remember { mutableStateOf(false) }
    var confirmRemove by remember { mutableStateOf(false) }
    val idle = State.busy.isEmpty()
    LazyColumn(verticalArrangement = Arrangement.spacedBy(12.dp)) {
        item {
            Header(stringResource(R.string.edit_title, pair.cloud))
            StatusLines()
        }
        item {
            SwitchRow(stringResource(R.string.download_only), stringResource(R.string.edit_download_only_help), pair.downloadOnly, idle) { on ->
                // Turning it on trashes what exists only on the phone at the next sync: ask first.
                if (on) confirmDownloadOnly = true else change(context) { setDownloadOnly(id, false) }
            }
        }
        item {
            SwitchRow(stringResource(R.string.paused), stringResource(R.string.edit_paused_help), pair.paused, idle) { on ->
                change(context) { setPaused(id, on) }
            }
        }
        item { OutlinedButton(onClick = { State.page = Page.Folders(id) }) { Text(stringResource(R.string.choose_folders)) } }
        item { OutlinedButton(onClick = { State.page = Page.Trash(id) }) { Text(stringResource(R.string.open_trash)) } }
        item {
            OutlinedButton(onClick = {
                State.scope.launch {
                    runCatching {
                        val url = withContext(Dispatchers.IO) { webUrl(id) }
                        context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
                    }.onFailure { State.message = it.text(context) }
                }
            }) { Text(stringResource(R.string.open_web)) }
        }
        item {
            OutlinedButton(enabled = idle && !pair.paused, onClick = {
                State.scope.launch {
                    runCatching { withContext(Dispatchers.IO) { forceFullScan(id) } }
                        .onFailure { State.message = it.text(context) }
                        .onSuccess {
                            State.page = Page.Main
                            syncNow(context, pair)
                        }
                }
            }) { Text(stringResource(R.string.full_check)) }
            Text(stringResource(R.string.full_check_help), style = MaterialTheme.typography.bodySmall)
        }
        item { Text(stringResource(R.string.edit_note), style = MaterialTheme.typography.bodySmall) }
        item {
            TextButton(enabled = idle, onClick = { confirmRemove = true }) {
                Text(stringResource(R.string.remove), color = MaterialTheme.colorScheme.error)
            }
        }
    }
    if (confirmDownloadOnly) {
        Confirm(
            stringResource(R.string.download_only_title), stringResource(R.string.download_only_text),
            stringResource(R.string.turn_on), { change(context) { setDownloadOnly(id, true) } },
        ) { confirmDownloadOnly = false }
    }
    if (confirmRemove) {
        Confirm(
            stringResource(R.string.remove_title), stringResource(R.string.remove_text), stringResource(R.string.remove),
            {
                Alerts.clearPair(context, id)
                State.run(context, context.getString(R.string.busy_removing)) {
                    try {
                        withContext(Dispatchers.IO) { removePair(id) }
                        State.page = Page.Main
                    } finally {
                        State.refresh(context.filesDir.path)
                    }
                }
            },
        ) { confirmRemove = false }
    }
}

@Composable
internal fun FoldersPage(id: String) {
    val context = LocalContext.current
    var path by rememberSaveable { mutableStateOf("") }
    var rows by remember { mutableStateOf<List<DirRow>?>(null) }
    var error by remember { mutableStateOf("") }
    var reload by remember { mutableIntStateOf(0) }
    var unticking by remember { mutableStateOf<DirRow?>(null) }
    LaunchedEffect(path, reload) {
        error = ""
        try {
            rows = withContext(Dispatchers.IO) { pairDirs(id, path) }
        } catch (e: Failure) {
            error = e.text(context)
        }
    }
    // Back goes up one folder before it leaves the page.
    BackHandler(path.isNotEmpty()) { path = path.substringBeforeLast('/', "") }
    fun set(row: DirRow, checked: Boolean) = State.run(context, context.getString(R.string.busy_saving)) {
        try {
            withContext(Dispatchers.IO) { setFolderChecked(id, row.path, checked) }
        } finally {
            reload++
        }
    }
    val idle = State.busy.isEmpty()
    LazyColumn(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        item {
            Header(stringResource(R.string.folders_title))
            Text(stringResource(R.string.folders_help), style = MaterialTheme.typography.bodySmall)
            StatusLines()
        }
        if (path.isNotEmpty()) item { FolderRow("..") { path = path.substringBeforeLast('/', "") } }
        val found = rows
        if (error.isNotEmpty()) {
            item { Text(error) }
        } else if (found == null) {
            item { LinearProgressIndicator(Modifier.fillMaxWidth()) }
        } else if (found.isEmpty()) {
            item { Text(stringResource(R.string.no_subfolders)) }
        } else {
            items(found, key = { it.path }) { row ->
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Checkbox(checked = row.checked, enabled = idle && row.enabled, onCheckedChange = { on ->
                        if (on) set(row, true) else unticking = row
                    })
                    Text(
                        row.path.substringAfterLast('/'),
                        Modifier.weight(1f).clickable { path = row.path }.padding(vertical = 12.dp),
                    )
                }
            }
        }
    }
    unticking?.let { row ->
        Confirm(
            stringResource(R.string.untick_title), stringResource(R.string.untick_text, row.path),
            stringResource(R.string.untick_confirm), { set(row, false) },
        ) { unticking = null }
    }
}

@Composable
internal fun TrashPage(id: String) {
    val context = LocalContext.current
    var view by remember { mutableStateOf<TrashView?>(null) }
    var error by remember { mutableStateOf("") }
    var reload by remember { mutableIntStateOf(0) }
    var emptying by remember { mutableStateOf(false) }
    LaunchedEffect(id, reload) {
        try {
            view = withContext(Dispatchers.IO) { trash(id) }
        } catch (e: Failure) {
            error = e.text(context)
        }
    }
    val idle = State.busy.isEmpty()
    LazyColumn(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        item {
            Header(stringResource(R.string.trash_title, State.pairs.find { it.id == id }?.cloud.orEmpty()))
            Text(stringResource(R.string.trash_help), style = MaterialTheme.typography.bodySmall)
            StatusLines()
            if (error.isNotEmpty()) Text(error)
        }
        val shown = view
        if (shown != null) {
            item {
                if (shown.files == 0UL) {
                    Text(stringResource(R.string.trash_nothing))
                } else {
                    Text(pluralStringResource(R.plurals.trash_summary, shown.files.toInt(), shown.files.toInt(), size(context, shown.bytes)))
                    OutlinedButton(enabled = idle, onClick = { emptying = true }) { Text(stringResource(R.string.trash_empty)) }
                    if (shown.files.toInt() > shown.items.size) {
                        Text(stringResource(R.string.trash_shown, shown.items.size), style = MaterialTheme.typography.bodySmall)
                    }
                }
            }
            items(shown.items, key = { "${it.batch}/${it.path}" }) { item ->
                Row(Modifier.fillMaxWidth(), Arrangement.SpaceBetween, Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text(item.path, maxLines = 2)
                        Text("${time(item.batch)} · ${size(context, item.size)}", style = MaterialTheme.typography.bodySmall)
                    }
                    // A download-only pair would trash the file again at the next sync.
                    if (State.pairs.find { it.id == id }?.downloadOnly != true) {
                        TextButton(enabled = idle, onClick = {
                            State.run(context, context.getString(R.string.busy_saving)) {
                                try {
                                    withContext(Dispatchers.IO) { trashRestore(id, item.batch, item.path) }
                                    State.message = context.getString(R.string.restored)
                                } finally {
                                    reload++
                                }
                            }
                        }) { Text(stringResource(R.string.restore)) }
                    }
                }
            }
        }
    }
    if (emptying) {
        Confirm(
            stringResource(R.string.trash_empty_title), stringResource(R.string.trash_empty_text),
            stringResource(R.string.trash_empty_confirm),
            {
                State.run(context, context.getString(R.string.busy_saving)) {
                    try {
                        withContext(Dispatchers.IO) { trashEmpty(id) }
                    } finally {
                        reload++
                    }
                }
            },
        ) { emptying = false }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun PrefsPage() {
    val context = LocalContext.current
    var schedule by remember { mutableStateOf(Schedule.load(context)) }
    var app by remember { mutableStateOf<AppSettings?>(null) }
    var transfers by remember { mutableFloatStateOf(4f) }
    var own by rememberSaveable { mutableStateOf(false) }
    var clientId by rememberSaveable { mutableStateOf("") }
    var clientSecret by rememberSaveable { mutableStateOf("") }
    LaunchedEffect(Unit) {
        withContext(Dispatchers.IO) { runCatching { settings() } }.onSuccess {
            app = it
            transfers = it.transfers.toFloat()
        }
    }
    val notifications = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {}
    fun update(new: Schedule) {
        // Syncs run without it; only the notifications are lost.
        if (schedule.minutes == 0 && new.minutes != 0 && Build.VERSION.SDK_INT >= 33) {
            notifications.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
        schedule = new
        new.apply(context)
    }
    fun save(newTransfers: Int, newDays: Int) {
        app = AppSettings(newTransfers.toUInt(), newDays.toUInt())
        State.scope.launch(Dispatchers.IO) { runCatching { setSettings(newTransfers.toUInt(), newDays.toUInt()) } }
    }
    val idle = State.busy.isEmpty()
    LazyColumn(verticalArrangement = Arrangement.spacedBy(12.dp)) {
        item {
            Header(stringResource(R.string.settings))
            StatusLines()
        }
        item {
            Text(stringResource(R.string.bg_title), style = MaterialTheme.typography.titleMedium)
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                listOf(0 to R.string.bg_off, 15 to R.string.bg_15, 60 to R.string.bg_60, 360 to R.string.bg_360).forEach { (minutes, name) ->
                    FilterChip(
                        selected = schedule.minutes == minutes,
                        onClick = { update(schedule.copy(minutes = minutes)) },
                        label = { Text(stringResource(name)) },
                    )
                }
            }
            if (schedule.minutes != 0) {
                SwitchRow(stringResource(R.string.bg_wifi), null, schedule.wifiOnly) { update(schedule.copy(wifiOnly = it)) }
                SwitchRow(stringResource(R.string.bg_charging), null, schedule.charging) { update(schedule.copy(charging = it)) }
                SwitchRow(stringResource(R.string.bg_battery), null, schedule.batteryNotLow) { update(schedule.copy(batteryNotLow = it)) }
            }
        }
        app?.let { current ->
            item {
                Text(stringResource(R.string.transfers_title, transfers.toInt()), style = MaterialTheme.typography.titleMedium)
                Slider(
                    value = transfers,
                    onValueChange = { transfers = it },
                    valueRange = 1f..16f,
                    steps = 14,
                    onValueChangeFinished = { save(transfers.toInt(), current.trashDays.toInt()) },
                )
            }
            item {
                Text(stringResource(R.string.trash_days_title), style = MaterialTheme.typography.titleMedium)
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    listOf(7 to R.string.days_7, 30 to R.string.days_30, 90 to R.string.days_90, 365 to R.string.days_365, 0 to R.string.days_forever)
                        .forEach { (days, name) ->
                            FilterChip(
                                selected = current.trashDays.toInt() == days,
                                onClick = { save(transfers.toInt(), days) },
                                label = { Text(stringResource(name)) },
                            )
                        }
                }
            }
        }
        item {
            Text(stringResource(R.string.account_title), style = MaterialTheme.typography.titleMedium)
            Text(stringResource(R.string.relogin_help), style = MaterialTheme.typography.bodySmall)
            Row(verticalAlignment = Alignment.CenterVertically) {
                Checkbox(checked = own, onCheckedChange = { own = it })
                Text(stringResource(R.string.own_client))
            }
            if (own) ClientFields(clientId, clientSecret, { clientId = it }, { clientSecret = it })
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(enabled = idle, onClick = {
                    signIn(context, true, if (own) clientId else "", if (own) clientSecret else "")
                }) { Text(stringResource(R.string.relogin)) }
                if (State.signingIn) {
                    OutlinedButton(onClick = {
                        State.scope.launch(Dispatchers.IO) { runCatching { cancelLogin() } }
                    }) { Text(stringResource(R.string.cancel_sign_in)) }
                }
            }
        }
    }
}
