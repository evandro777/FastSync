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
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.selection.selectable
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
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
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

/** How a pair is called on its card and in its pages: its phone folder (every new pair has the same Dropbox name). */
internal fun pairName(local: String) = local.removePrefix("${Environment.getExternalStorageDirectory().path}/")

/** The path of a folder picked in the phone's own storage; `null` for an SD card, a cloud app and the like. */
private fun sharedPath(tree: Uri): String? {
    if (tree.authority != "com.android.externalstorage.documents") return null
    val id = DocumentsContract.getTreeDocumentId(tree)
    val shared = Environment.getExternalStorageDirectory().path
    return if (id.startsWith("primary:")) "$shared/${id.removePrefix("primary:")}".trimEnd('/') else null
}

/** Add: sign in to the Dropbox account first (as on the desktop), then choose its folders and the phone folder. */
@Composable
internal fun AddPage() {
    val id = State.adding
    if (id != null) return AddForm(id)
    LazyColumn(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        item { Header(stringResource(R.string.add_pair)) }
        item { StatusLines() }
        item { SignInBlock(State.busy.isEmpty()) }
    }
}

/** `account`: the login the sign-in made; it is no pair until Save. */
@Composable
private fun AddForm(account: String) {
    val context = LocalContext.current
    var local by rememberSaveable { mutableStateOf("") }
    var downloadOnly by rememberSaveable { mutableStateOf(false) }
    // The whole Dropbox unless the user ticks folders: the same choice as the desktop's, saved once with the pair.
    var choice by remember { mutableStateOf(Choice(false, emptyList(), emptyList())) }
    val dirs = rememberDirs { pairDirs(account, it) }
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        if (uri != null) {
            val path = sharedPath(uri)
            if (path == null) State.message = context.getString(R.string.phone_outside) else local = path
        }
    }
    val idle = State.busy.isEmpty()
    // The status stays outside the list: an error must show next to the button, however far the list is scrolled.
    Column {
        LazyColumn(Modifier.weight(1f, fill = false), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            item { Header(stringResource(R.string.add_pair)) }
            item {
                Text(if (local.isEmpty()) stringResource(R.string.phone_none) else stringResource(R.string.phone_chosen, local))
                OutlinedButton(onClick = { State.message = ""; picker.launch(null) }) { Text(stringResource(R.string.choose_phone)) }
            }
            item { SwitchRow(stringResource(R.string.add_download_only), null, downloadOnly) { downloadOnly = it } }
            folderChoice(dirs, choice, idle) { choice = it }
            // After the choices it depends on, not before them.
            item {
                val everything = !choice.includeOnly && choice.excluded.isEmpty()
                Button(
                    enabled = idle && State.allFiles && local.isNotEmpty() && !(choice.includeOnly && choice.included.isEmpty()),
                    onClick = {
                        State.run(context, context.getString(R.string.busy_adding), service = true) {
                            withContext(Dispatchers.IO) { addPair(account, local, downloadOnly, choice) }
                            State.refresh(context.filesDir.path)
                            State.adding = null
                            State.forget(account)
                            State.page = Page.Main
                            // As on the desktop, a new pair starts syncing at once (the pair's id is the login's).
                            runSync(context, account)
                        }
                    },
                ) { Text(stringResource(if (everything) R.string.sync_all else R.string.sync_chosen)) }
            }
        }
        StatusLines()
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
            Header(stringResource(R.string.log_title, pairName(pair.local)))
            if (error.isNotEmpty()) Text(error)
            if (lines == null && error.isEmpty()) Text(stringResource(R.string.loading))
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
                        line.path.startsWith("include:") -> stringResource(R.string.stop_include, line.path.removePrefix("include:"))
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
            Header(stringResource(R.string.edit_title, pairName(pair.local)))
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
        item { SignInAgain(id, idle) }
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
    val dirs = rememberDirs { pairDirs(id, it) }
    var saved by remember { mutableStateOf<Choice?>(null) }
    var draft by remember { mutableStateOf<Choice?>(null) }
    var error by remember { mutableStateOf("") }
    var narrowing by remember { mutableStateOf(false) }
    LaunchedEffect(id) {
        try {
            val now = withContext(Dispatchers.IO) { pairChoice(id) }
            saved = now
            draft = now
        } catch (e: Failure) {
            error = e.text(context)
        }
    }
    val idle = State.busy.isEmpty()
    fun save(choice: Choice) = State.run(context, context.getString(R.string.busy_saving)) {
        withContext(Dispatchers.IO) { saveChoice(id, choice) }
        State.page = Page.Main
    }
    // The status stays outside the list, as on the Add form.
    Column {
        LazyColumn(Modifier.weight(1f, fill = false), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            item {
                Header(stringResource(R.string.folders_title))
                if (error.isNotEmpty()) Text(error)
            }
            val now = draft
            val before = saved
            if (now != null && before != null) {
                folderChoice(dirs, now, idle) { draft = it }
                item {
                    Button(
                        enabled = idle && now != before && !(now.includeOnly && now.included.isEmpty()),
                        // Leaving something out moves its phone copy to the trash: ask first, the cloud keeps its copy.
                        onClick = { if (narrows(before, now)) narrowing = true else save(now) },
                    ) { Text(stringResource(R.string.save_folders)) }
                }
            } else if (error.isEmpty()) {
                item { LinearProgressIndicator(Modifier.fillMaxWidth()) }
            }
        }
        StatusLines()
    }
    val now = draft
    if (narrowing && now != null) {
        Confirm(
            stringResource(R.string.narrow_title), stringResource(R.string.narrow_text),
            stringResource(R.string.narrow_confirm), { save(now) },
        ) { narrowing = false }
    }
}

/** Whether saving [new] over [old] takes a folder out of the sync, so its phone copy goes to the trash. */
private fun narrows(old: Choice, new: Choice): Boolean =
    new.includeOnly || new.excluded.any { it !in (if (old.includeOnly) emptyList() else old.excluded) }

/** The cloud folders under one path of a picker, with the page's way of going up (the back button too). */
internal class Dirs(val path: String, val names: List<String>?, val error: String, val open: (String) -> Unit)

@Composable
internal fun rememberDirs(list: suspend (String) -> List<String>): Dirs {
    val context = LocalContext.current
    var path by rememberSaveable { mutableStateOf("") }
    var names by remember { mutableStateOf<List<String>?>(null) }
    var error by remember { mutableStateOf("") }
    LaunchedEffect(path) {
        names = null
        error = ""
        try {
            names = withContext(Dispatchers.IO) { list(path) }
        } catch (e: Failure) {
            error = e.text(context)
        }
    }
    BackHandler(path.isNotEmpty()) { path = path.substringBeforeLast('/', "") }
    return Dirs(path, names, error) { path = it }
}

/**
 * The folder picker of the Add and Folders pages: the two modes, then the folders with a checkbox each. Ticks only
 * change [choice] (`change`); the page saves it once, as the desktop dialog does.
 */
internal fun LazyListScope.folderChoice(dirs: Dirs, choice: Choice, enabled: Boolean, change: (Choice) -> Unit) {
    item {
        ModeRow(stringResource(R.string.folders_mode_exclude), !choice.includeOnly, enabled) { change(choice.copy(includeOnly = false)) }
        ModeRow(stringResource(R.string.folders_mode_include), choice.includeOnly, enabled) { change(choice.copy(includeOnly = true)) }
        Text(
            stringResource(if (choice.includeOnly) R.string.folders_help_include else R.string.folders_help),
            style = MaterialTheme.typography.bodySmall,
        )
        if (choice.includeOnly && choice.included.isEmpty()) {
            Text(stringResource(R.string.folders_tick_first), style = MaterialTheme.typography.bodySmall)
        }
    }
    if (dirs.path.isNotEmpty()) item { FolderRow(stringResource(R.string.up_folder)) { dirs.open(dirs.path.substringBeforeLast('/', "")) } }
    val found = dirs.names
    if (dirs.error.isNotEmpty()) {
        item { Text(dirs.error) }
    } else if (found == null) {
        item { LinearProgressIndicator(Modifier.fillMaxWidth()) }
    } else if (found.isEmpty()) {
        item { Text(stringResource(R.string.no_subfolders)) }
    } else {
        items(found, key = { it }) { path ->
            val row = rowState(choice, path)
            Row(verticalAlignment = Alignment.CenterVertically) {
                val name = path.substringAfterLast('/')
                // The name opens the folder, so the box carries it for TalkBack instead of a merged row.
                Checkbox(
                    checked = row.checked,
                    enabled = enabled && row.enabled,
                    onCheckedChange = { on -> change(toggleChoice(choice, path, on)) },
                    modifier = Modifier.semantics { contentDescription = name },
                )
                Text(name, Modifier.weight(1f).clickable { dirs.open(path) }.padding(vertical = 12.dp))
            }
        }
    }
}

@Composable
private fun ModeRow(name: String, selected: Boolean, enabled: Boolean, choose: () -> Unit) {
    Row(
        Modifier.fillMaxWidth().heightIn(min = 48.dp).selectable(selected, enabled, Role.RadioButton, onClick = choose),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        RadioButton(selected = selected, onClick = null, enabled = enabled)
        Text(name, Modifier.padding(start = 8.dp, top = 8.dp, bottom = 8.dp))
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
            Header(stringResource(R.string.trash_title, pairName(State.pairs.find { it.id == id }?.local.orEmpty())))
            Text(stringResource(R.string.trash_help), style = MaterialTheme.typography.bodySmall)
            StatusLines()
            if (error.isNotEmpty()) Text(error)
            if (view == null && error.isEmpty()) Text(stringResource(R.string.loading))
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
    }
}

/** A new login for this pair's Dropbox account (revoked, or the user's own client ID). */
@Composable
private fun SignInAgain(id: String, idle: Boolean) {
    val context = LocalContext.current
    var own by rememberSaveable { mutableStateOf(false) }
    var clientId by rememberSaveable { mutableStateOf("") }
    var clientSecret by rememberSaveable { mutableStateOf("") }
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text(stringResource(R.string.account_title), style = MaterialTheme.typography.titleMedium)
        Text(stringResource(R.string.relogin_help), style = MaterialTheme.typography.bodySmall)
        Row(Modifier.toggleable(own, role = Role.Checkbox, onValueChange = { own = it }), verticalAlignment = Alignment.CenterVertically) {
            Checkbox(checked = own, onCheckedChange = null)
            Text(stringResource(R.string.own_client))
        }
        if (own) ClientFields(clientId, clientSecret, { clientId = it }, { clientSecret = it })
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Button(enabled = idle, onClick = {
                signIn(context, id, if (own) clientId else "", if (own) clientSecret else "")
            }) { Text(stringResource(R.string.relogin)) }
            if (State.signingIn) {
                OutlinedButton(onClick = {
                    State.scope.launch(Dispatchers.IO) { runCatching { cancelLogin() } }
                }) { Text(stringResource(R.string.cancel_sign_in)) }
            }
        }
    }
}
