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
import androidx.compose.foundation.rememberScrollState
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
    fontSize: Float,
    open: () -> Result<NativeTerminalViewFfi>,
    onFontSizeChanged: (Float) -> Unit,
    onBack: () -> Unit,
) {
    val opened = remember(host) { open() }
    var status by remember(host) { mutableStateOf("connecting to $host") }
    var surfaceError by remember(host) { mutableStateOf<String?>(null) }
    var view by remember(host) { mutableStateOf<NativeTerminalView?>(null) }
    var sticky by remember(host) {
        mutableStateOf(NativeModifiersFfi(shift = false, control = false, alt = false, meta = false))
    }

    BackHandler(onBack = onBack)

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
            TextButton(onClick = onBack) { Text("Back") }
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
        ContextCompat.registerReceiver(context, receiver, filter, ContextCompat.RECEIVER_EXPORTED)
        onDispose { context.unregisterReceiver(receiver) }
    }
}

private const val STATUS_POLL_MS = 500L
private const val DUMP_SCREEN_ACTION = "io.bmux.android.DUMP_SCREEN"
private const val SET_FONT_ACTION = "io.bmux.android.SET_FONT"
private const val SCREEN_TAG = "BmuxScreen"
