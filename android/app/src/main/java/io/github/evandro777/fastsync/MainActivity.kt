package io.github.evandro777.fastsync

import android.os.Bundle
import android.os.Environment
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.fastsync_android.cancelLogin
import uniffi.fastsync_android.discardLogin

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        Schedule.reapply(this)
        State.run(this, getString(R.string.busy_starting)) { State.refresh(filesDir.path) }
        setContent {
            MaterialTheme(if (isSystemInDarkTheme()) darkColorScheme() else lightColorScheme()) {
                Surface(Modifier.fillMaxSize()) {
                    Box(Modifier.safeDrawingPadding().padding(16.dp)) {
                        BackHandler(State.page != Page.Main) { State.page = State.page.parent() }
                        // Leaving Add drops its login (and stops one still being made). Keyed on `adding` too: a
                        // sign-in that ends after the user left Add is dropped as well.
                        LaunchedEffect(State.page, State.adding, State.signingNew) {
                            if (State.page == Page.Add) return@LaunchedEffect
                            if (State.signingNew) withContext(Dispatchers.IO) { cancelLogin() }
                            val id = State.adding ?: return@LaunchedEffect
                            withContext(Dispatchers.IO) { discardLogin(id) }
                            if (State.adding == id) State.adding = null
                        }
                        when (val page = State.page) {
                            Page.Main -> MainPage()
                            Page.Add -> AddPage()
                            Page.Prefs -> PrefsPage()
                            is Page.Log -> LogPage(page.pair)
                            is Page.Edit -> EditPage(page.id)
                            is Page.Folders -> FoldersPage(page.id)
                            is Page.Trash -> TrashPage(page.id)
                        }
                    }
                }
            }
        }
    }

    override fun onResume() {
        super.onResume()
        State.allFiles = Environment.isExternalStorageManager()
        // A background run may have changed the cards.
        State.refreshQuietly()
    }
}
