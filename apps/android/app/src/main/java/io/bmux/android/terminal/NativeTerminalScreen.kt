package io.bmux.android.terminal

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.util.Log
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.systemBarsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.DrawerValue
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.ModalDrawerSheet
import androidx.compose.material3.ModalNavigationDrawer
import androidx.compose.material3.NavigationDrawerItem
import androidx.compose.material3.rememberDrawerState
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.ui.text.font.FontWeight
import kotlinx.coroutines.launch
import uniffi.bmux_mobile_ffi.NativeTabFfi
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import io.bmux.android.BuildConfig
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import uniffi.bmux_mobile_ffi.NativeKeyFfi
import uniffi.bmux_mobile_ffi.NativeModifiersFfi
import uniffi.bmux_mobile_ffi.NativeTerminalViewFfi
import uniffi.bmux_mobile_ffi.NativeViewStatusFfi

/** A paired host's bmux attach, drawn natively by the Rust renderer, full screen. */
@Composable
fun NativeTerminalScreen(
    host: String,
    session: String?,
    fontSize: Float,
    open: () -> Result<NativeTerminalViewFfi>,
    onFontSizeChanged: (Float) -> Unit,
    onBack: () -> Unit,
) {
    val opened = remember(host, session) { open() }
    var status by remember(host, session) { mutableStateOf("connecting to $host") }
    var surfaceError by remember(host, session) { mutableStateOf<String?>(null) }
    var view by remember(host, session) { mutableStateOf<NativeTerminalView?>(null) }
    var sticky by remember(host, session) {
        mutableStateOf(NativeModifiersFfi(shift = false, control = false, alt = false, meta = false))
    }

    val drawer = rememberDrawerState(DrawerValue.Closed)
    val scope = rememberCoroutineScope()
    var tabs by remember(host, session) { mutableStateOf<List<NativeTabFfi>>(emptyList()) }
    var tabsError by remember(host, session) { mutableStateOf<String?>(null) }

    // Back closes the drawer first, then leaves the terminal.
    BackHandler { if (drawer.isOpen) scope.launch { drawer.close() } else onBack() }

    val terminal = opened.getOrNull()
    if (terminal == null) {
        Column(Modifier.fillMaxSize().systemBarsPadding().padding(16.dp)) {
            Text("Could not open $host: ${opened.exceptionOrNull()?.message}", color = MaterialTheme.colorScheme.error)
            TextButton(onClick = onBack) { Text("Back") }
        }
        return
    }

    DisposableEffect(terminal) {
        onDispose {
            terminal.detach()
            terminal.close()
        }
    }
    LaunchedEffect(terminal) {
        while (true) {
            val snapshot = withContext(Dispatchers.IO) { terminal.snapshot() }
            status = when (val state = snapshot.status) {
                NativeViewStatusFfi.AwaitingSurface -> "waiting for the screen"
                NativeViewStatusFfi.Connecting -> "connecting to $host"
                NativeViewStatusFfi.Attached ->
                    if (snapshot.engaged) {
                        "$host  ${snapshot.columns}x${snapshot.rows}"
                    } else {
                        "$host  watching (type to size it to this screen)"
                    }
                NativeViewStatusFfi.Ended -> "detached from $host"
                is NativeViewStatusFfi.Failed -> "failed: ${state.message}"
            }
            delay(STATUS_POLL_MS)
        }
    }
    if (BuildConfig.DEBUG) ScreenTextDump(terminal)

    fun runAction(action: String) {
        scope.launch {
            withContext(Dispatchers.IO) { runCatching { terminal.runAction(action) } }
                .onFailure { Log.w("BmuxNativeTerminal", "action failed: $action", it) }
            drawer.close()
            // The drawer took focus from the terminal; hand it back (and the keyboard
            // with it), so typing goes on into the tab just switched to.
            view?.showKeyboard()
        }
    }

    // Swiping is off: the terminal's own drags (scroll, select) must never open it.
    ModalNavigationDrawer(
        drawerState = drawer,
        gesturesEnabled = drawer.isOpen,
        drawerContent = {
            ModalDrawerSheet {
                TabsDrawer(tabs = tabs, error = tabsError, onAction = ::runAction)
            }
        },
    ) {
    Column(
        Modifier
            .fillMaxSize()
            .background(Color.Black)
            .systemBarsPadding()
            .imePadding(),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth().background(MaterialTheme.colorScheme.surface),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            TextButton(onClick = {
                scope.launch {
                    drawer.open()
                    val listed = withContext(Dispatchers.IO) { runCatching { terminal.listTabs() } }
                    tabs = listed.getOrDefault(emptyList())
                    tabsError = listed.exceptionOrNull()?.message
                }
            }) { Text("☰") }
            // Leaving the terminal (this, or the system Back) ends the attachment.
            TextButton(onClick = onBack) { Text("Disconnect") }
            Text(
                text = surfaceError?.let { "renderer: $it" } ?: status,
                style = MaterialTheme.typography.labelMedium,
                modifier = Modifier.weight(1f),
                maxLines = 1,
            )
        }
        AndroidView(
            factory = { context ->
                NativeTerminalView(context, terminal, fontSize, onFontSizeChanged) { error ->
                    surfaceError = error
                }.also { created ->
                    created.onStickyChanged = { sticky = it }
                    view = created
                }
            },
            modifier = Modifier.fillMaxWidth().weight(1f),
        )
        ExtraKeys(
            sticky = sticky,
            onKey = { key -> view?.pressKey(key) },
            onPaste = { view?.paste() },
            onText = { text -> view?.typeText(text) },
            onToggleControl = { view?.let { it.sticky = it.sticky.copy(control = !it.sticky.control) } },
            onToggleAlt = { view?.let { it.sticky = it.sticky.copy(alt = !it.sticky.alt) } },
        )
    }
    }
}

/** The host's tabs by workspace (tap to show one here) and pane actions for this view. */
@Composable
private fun TabsDrawer(tabs: List<NativeTabFfi>, error: String?, onAction: (String) -> Unit) {
    Column(Modifier.fillMaxSize().padding(vertical = 8.dp)) {
        Text(
            "Tabs",
            style = MaterialTheme.typography.titleMedium,
            fontWeight = FontWeight.Bold,
            modifier = Modifier.padding(horizontal = 24.dp, vertical = 8.dp),
        )
        error?.let {
            Text(it, color = MaterialTheme.colorScheme.error, modifier = Modifier.padding(horizontal = 24.dp))
        }
        // The host lists tabs workspace by workspace; this view's own tabs lead each
        // workspace, and the others (only running on the host) are dimmer.
        val workspaces = tabs.groupBy { it.workspace }
        LazyColumn(Modifier.weight(1f)) {
            for ((workspace, members) in workspaces) {
                if (workspaces.size > 1 || workspace.isNotBlank()) {
                    item(key = "workspace:$workspace") {
                        Text(
                            workspace.ifBlank { "Workspace" },
                            style = MaterialTheme.typography.labelLarge,
                            color = MaterialTheme.colorScheme.primary,
                            modifier = Modifier.padding(start = 28.dp, end = 24.dp, top = 12.dp, bottom = 4.dp),
                        )
                    }
                }
                items(members, key = { it.id }) { tab ->
                    NavigationDrawerItem(
                        label = {
                            Text(
                                tab.name,
                                color = if (tab.inView || tab.active) {
                                    Color.Unspecified
                                } else {
                                    MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.7f)
                                },
                            )
                        },
                        selected = tab.active,
                        onClick = { onAction(tab.action) },
                        modifier = Modifier.padding(horizontal = 12.dp),
                    )
                }
            }
        }
        HorizontalDivider()
        for ((label, action) in DRAWER_ACTIONS) {
            NavigationDrawerItem(
                label = { Text(label) },
                selected = false,
                onClick = { onAction(action) },
                modifier = Modifier.padding(horizontal = 12.dp),
            )
        }
    }
}

/** Pane and tab actions, as the default keybindings name them. */
private val DRAWER_ACTIONS = listOf(
    "New tab" to "plugin:bmux.tabs:new-tab",
    "Split right" to "plugin:bmux.tabs:split-pane --direction vertical",
    "Split down" to "plugin:bmux.tabs:split-pane --direction horizontal",
    "Zoom pane" to "plugin:bmux.tabs:zoom-pane",
    "Close pane" to "plugin:bmux.tabs:close-active-pane",
)

/** Keys a phone keyboard lacks, one row above it. Ctrl and Alt latch for the next key. */
@Composable
private fun ExtraKeys(
    sticky: NativeModifiersFfi,
    onKey: (NativeKeyFfi) -> Unit,
    onPaste: () -> Unit,
    onText: (String) -> Unit,
    onToggleControl: () -> Unit,
    onToggleAlt: () -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .background(MaterialTheme.colorScheme.surface)
            .horizontalScroll(rememberScrollState())
            .padding(horizontal = 4.dp),
        horizontalArrangement = Arrangement.spacedBy(4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        KeyButton("Esc") { onKey(NativeKeyFfi.Escape) }
        FilterChip(selected = sticky.control, onClick = onToggleControl, label = { Text("Ctrl") })
        FilterChip(selected = sticky.alt, onClick = onToggleAlt, label = { Text("Alt") })
        KeyButton("Tab") { onKey(NativeKeyFfi.Tab) }
        KeyButton("Paste") { onPaste() }
        KeyButton("←") { onKey(NativeKeyFfi.Left) }
        KeyButton("↓") { onKey(NativeKeyFfi.Down) }
        KeyButton("↑") { onKey(NativeKeyFfi.Up) }
        KeyButton("→") { onKey(NativeKeyFfi.Right) }
        for (symbol in listOf("|", "/", "-", "~", "`")) {
            KeyButton(symbol) { onText(symbol) }
        }
        KeyButton("PgUp") { onKey(NativeKeyFfi.PageUp) }
        KeyButton("PgDn") { onKey(NativeKeyFfi.PageDown) }
    }
}

@Composable
private fun KeyButton(label: String, onClick: () -> Unit) {
    TextButton(onClick = onClick) { Text(label) }
}

/**
 * Debug builds only: `adb shell am broadcast -a io.bmux.android.DUMP_SCREEN` logs the
 * terminal's current text under the `BmuxScreen` tag (scripts/android.sh screen-text),
 * and `-a io.bmux.android.SET_FONT --ef size N` zooms as a pinch would
 * (scripts/android.sh font N): neither is reachable by touch alone in an emulator.
 * Only senders holding DUMP may send them: the shell (`adb`) and the system, never another
 * app, so no app on the phone can read the terminal's text this way.
 */
@Composable
private fun ScreenTextDump(terminal: NativeTerminalViewFfi) {
    val context = LocalContext.current
    DisposableEffect(terminal) {
        val receiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context, intent: Intent) {
                if (intent.action == SET_FONT_ACTION) {
                    val applied = runCatching { terminal.setFontSize(intent.getFloatExtra("size", 0f)) }
                    Log.i(SCREEN_TAG, "font ${applied.getOrNull() ?: applied.exceptionOrNull()}")
                    return
                }
                val rows = terminal.screenText()
                Log.i(SCREEN_TAG, "begin ${rows.size} rows")
                rows.forEachIndexed { index, row -> Log.i(SCREEN_TAG, "%3d|%s".format(index + 1, row.trimEnd())) }
                Log.i(SCREEN_TAG, "end")
            }
        }
        val filter = IntentFilter(DUMP_SCREEN_ACTION).apply { addAction(SET_FONT_ACTION) }
        // Exported, for the shell's broadcasts, but only to senders holding DUMP.
        ContextCompat.registerReceiver(
            context,
            receiver,
            filter,
            android.Manifest.permission.DUMP,
            null,
            ContextCompat.RECEIVER_EXPORTED,
        )
        onDispose { context.unregisterReceiver(receiver) }
    }
}

private const val STATUS_POLL_MS = 500L
private const val DUMP_SCREEN_ACTION = "io.bmux.android.DUMP_SCREEN"
private const val SET_FONT_ACTION = "io.bmux.android.SET_FONT"
private const val SCREEN_TAG = "BmuxScreen"
