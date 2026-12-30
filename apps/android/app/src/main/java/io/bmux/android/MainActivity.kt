package io.bmux.android

import android.Manifest
import android.app.Application
import android.content.ComponentName
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.content.Intent
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.viewModelScope
import androidx.lifecycle.viewmodel.compose.viewModel
import io.bmux.android.terminal.AndroidClipboard
import io.bmux.android.terminal.NativeTerminalScreen
import java.io.File
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.bmux_mobile_ffi.ConnectionStateFfi
import uniffi.bmux_mobile_ffi.MobileApiFfi
import uniffi.bmux_mobile_ffi.MobileFfiException
import uniffi.bmux_mobile_ffi.NativeTerminalViewFfi
import uniffi.bmux_mobile_ffi.PairedHostFfi
import uniffi.bmux_mobile_ffi.PairedHostRoleFfi
import uniffi.bmux_mobile_ffi.PairingStateFfi
import uniffi.bmux_mobile_ffi.PairingStatusFfi

class MainActivity : ComponentActivity() {
    /** A pairing link the app was opened with (a scanned pairing QR code). */
    private val incomingPairingLink = mutableStateOf<String?>(null)

    /** A host (and session) to open the terminal on: an agent notification was tapped. */
    private val incomingTerminal = mutableStateOf<Pair<String, String?>?>(null)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        incomingPairingLink.value = pairingLinkOf(intent)
        incomingTerminal.value = terminalOf(intent)
        setContent {
            MaterialTheme {
                val vm: MainViewModel = viewModel()
                val link = incomingPairingLink.value
                LaunchedEffect(link) {
                    if (link != null) {
                        // Any app can open a pairing link here: it only offers the pairing
                        // (host key shown, nothing dialed) and leaves an open terminal be.
                        vm.offerPairingLink(link)
                        incomingPairingLink.value = null
                    }
                }
                val terminal = incomingTerminal.value
                LaunchedEffect(terminal) {
                    if (terminal != null) {
                        vm.openTerminalFor(terminal.first, terminal.second)
                        incomingTerminal.value = null
                    }
                }
                MainScreen(vm)
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        pairingLinkOf(intent)?.let { incomingPairingLink.value = it }
        terminalOf(intent)?.let { incomingTerminal.value = it }
    }

    companion object {
        private const val ACTION_OPEN_TERMINAL = "io.bmux.android.OPEN_TERMINAL"
        private const val EXTRA_HOST = "host"
        private const val EXTRA_SESSION = "session"

        /** The non-exported alias (the manifest's `.OpenTerminal`) terminal intents come through. */
        private val OPEN_TERMINAL_ALIAS = "${MainActivity::class.java.`package`!!.name}.OpenTerminal"

        /**
         * The host and session [intent] opens a terminal on. Only an intent that came through
         * the non-exported alias counts: MainActivity itself is exported (the launcher, pairing
         * links), so any app could send it this action.
         */
        fun terminalOf(intent: Intent?): Pair<String, String?>? =
            intent?.takeIf { it.action == ACTION_OPEN_TERMINAL && it.component?.className == OPEN_TERMINAL_ALIAS }
                ?.getStringExtra(EXTRA_HOST)
                ?.let { host -> host to intent.getStringExtra(EXTRA_SESSION) }

        /** Opens saved host [host]'s terminal on [session] (an agent notification's target). */
        fun openTerminalIntent(context: Context, host: String, session: String?): Intent =
            Intent()
                .setComponent(ComponentName(context, OPEN_TERMINAL_ALIAS))
                .setAction(ACTION_OPEN_TERMINAL)
                .putExtra(EXTRA_HOST, host)
                .putExtra(EXTRA_SESSION, session)
                .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
    }

    private fun pairingLinkOf(intent: Intent?): String? =
        intent?.takeIf { it.action == Intent.ACTION_VIEW }
            ?.dataString
            ?.takeIf(::isPairingLink)
}

/** The https form of a pairing link (`bmux remote pair`'s QR code): the link's base32 in the fragment. */
const val PAIRING_WEB_PREFIX = "https://bmux.dev/p#"

/** Whether [text] is a pairing link, in its `bmux-pair:` or https form (the core checks the rest). */
fun isPairingLink(text: String): Boolean =
    text.startsWith("bmux-pair:") || text.startsWith(PAIRING_WEB_PREFIX)

/**
 * The app-private directory holding this device's key and saved hosts. It is excluded from
 * backups: a restored copy of the device key on another phone would impersonate this one.
 */
fun mobileStorageDir(context: Context): String =
    File(context.applicationContext.noBackupFilesDir, "bmux").absolutePath

/** A saved paired host as the UI shows it. */
data class HostUi(
    val alias: String,
    val hostKey: String,
    val role: String,
    val lastPath: String?,
) {
    val shortKey: String get() = hostKey.take(12)
}

/**
 * A pairing link the app was handed (by another app, a link or the scanner), read but not used
 * yet: pairing starts only when the user taps Pair after comparing [hostKey] with the host's.
 */
data class PendingPairingUi(
    /** The secret link, in its `bmux-pair:` form; never shown or logged. */
    val link: String,
    val hostKey: String,
    /** The name this host is already saved under here, if any. */
    val savedAlias: String?,
) {
    /** As `bmux remote pair` prints it: the first 12 characters. */
    val shortKey: String get() = hostKey.take(12)

    override fun toString(): String = "PendingPairingUi(hostKey=$hostKey, savedAlias=$savedAlias)"
}

/** A pairing in progress, or the outcome of the last one. */
data class PairingUi(
    val id: String,
    val status: PairingStatusFfi,
    val phrase: String?,
    val error: String?,
    /** The host key the link pins, set when the app read the link first. */
    val hostKey: String? = null,
    /** Started from the prompt over an open terminal: its progress shows there too. */
    val overTerminal: Boolean = false,
) {
    val shortKey: String? get() = hostKey?.take(12)

    val finished: Boolean
        get() = status == PairingStatusFfi.PAIRED ||
            status == PairingStatusFfi.FAILED ||
            status == PairingStatusFfi.CANCELLED
}

data class MainUiState(
    val loading: Boolean = false,
    val hosts: List<HostUi> = emptyList(),
    val pairing: PairingUi? = null,
    /** A pairing link waiting for the user's Pair, with what it names. */
    val pendingPairing: PendingPairingUi? = null,
    /** The host whose agents are watched in the background, if any. */
    val watchedHost: String? = null,
    val selectedSession: String = "",
    val activeTerminalHost: HostUi? = null,
    val lastConnection: String = "",
    val info: String = "",
    val warning: String? = null,
)

class MainViewModel(application: Application) : AndroidViewModel(application) {
    private val gateway = MobileGateway(application)
    private var pairingPoll: Job? = null

    var state by mutableStateOf(MainUiState(info = gateway.startupInfo, watchedHost = gateway.watchedHost()))
        private set

    var pairingLink by mutableStateOf("")
    var hostAlias by mutableStateOf("")

    init {
        refreshHosts()
        // The system may have stopped the watcher while the app was away: resume it.
        state.watchedHost?.let { gateway.startReconnectService(it, null) }
    }

    fun refreshHosts() {
        viewModelScope.launch {
            state = state.copy(loading = true, warning = null)
            val loaded = withContext(Dispatchers.IO) { gateway.listHosts() }
            state = loaded.fold(
                onSuccess = { state.copy(loading = false, hosts = it) },
                onFailure = { state.copy(loading = false, warning = it.message) },
            )
        }
    }

    /** Start pairing with the host whose `bmux remote pair` link was pasted. */
    fun startPairing() {
        val link = pairingLink.trim()
        if (link.isEmpty()) {
            state = state.copy(warning = "Paste the pairing link from `bmux remote pair` on the host")
            return
        }
        beginPairing(link, hostKey = null, overTerminal = false) {
            // The link is single-use and secret: never keep it after it is sent.
            pairingLink = ""
        }
    }

    /**
     * Offer to pair through [link], which another app, a web link or the scanner handed the
     * app: read it (nothing is dialed) and ask the user, showing the host key it pins.
     */
    fun offerPairingLink(link: String) {
        viewModelScope.launch {
            val read = withContext(Dispatchers.IO) { gateway.inspectPairingLink(link.trim()) }
            read.fold(
                onSuccess = { state = state.copy(pendingPairing = it, warning = null) },
                onFailure = { state = state.copy(warning = it.message ?: "Not a bmux pairing link") },
            )
        }
    }

    /** The user scanned [link] in the app's own scanner: pair at once, as with a pasted link. */
    fun pairScanned(link: String) {
        beginPairing(link.trim(), hostKey = null, overTerminal = false) {}
    }

    fun warn(message: String) {
        state = state.copy(warning = message)
    }

    /** The user tapped Pair on an offered link. */
    fun confirmPendingPairing() {
        val pending = state.pendingPairing ?: return
        state = state.copy(pendingPairing = null)
        beginPairing(pending.link, pending.hostKey, overTerminal = state.activeTerminalHost != null) {}
    }

    /** The user declined an offered link: it is dropped, never used. */
    fun dismissPendingPairing() {
        state = state.copy(pendingPairing = null)
    }

    private fun beginPairing(link: String, hostKey: String?, overTerminal: Boolean, onStarted: () -> Unit) {
        AlphaTelemetry.log(AlphaEventKind.PairStart, "alias=${hostAlias.ifBlank { "auto" }}")
        viewModelScope.launch {
            state = state.copy(warning = null)
            val started = withContext(Dispatchers.IO) {
                // A pasted link is read first too, so the progress card names the host key.
                val key = hostKey ?: gateway.inspectPairingLink(link).getOrNull()?.hostKey
                gateway.startPairing(link, hostAlias.trim().ifBlank { null }, deviceLabel())
                    .map { it.copy(hostKey = key, overTerminal = overTerminal) }
            }
            started.fold(
                onSuccess = { pairing ->
                    onStarted()
                    state = state.copy(pairing = pairing)
                    followPairing(pairing.id)
                },
                onFailure = { state = state.copy(warning = it.message ?: "Pairing failed") },
            )
        }
    }

    fun cancelPairing() {
        val pairing = state.pairing ?: return
        pairingPoll?.cancel()
        viewModelScope.launch {
            val cancelled = withContext(Dispatchers.IO) { gateway.cancelPairing(pairing.id) }
            val next = cancelled.getOrNull()?.let { it.copy(hostKey = pairing.hostKey, overTerminal = pairing.overTerminal) }
            state = state.copy(pairing = next ?: pairing.copy(status = PairingStatusFfi.CANCELLED))
        }
    }

    fun dismissPairing() {
        if (state.pairing?.finished == true) {
            state = state.copy(pairing = null)
        }
    }

    fun clearWarning() {
        state = state.copy(warning = null)
    }

    /** Follow a pairing until it finishes. The state is local, so reading it often is cheap. */
    private fun followPairing(id: String) {
        pairingPoll?.cancel()
        pairingPoll = viewModelScope.launch {
            while (true) {
                delay(PAIRING_POLL_MS)
                val current = withContext(Dispatchers.IO) { gateway.pairingState(id) }.getOrElse {
                    state = state.copy(warning = it.message)
                    return@launch
                }
                val previous = state.pairing
                state = state.copy(
                    pairing = current.copy(
                        hostKey = previous?.hostKey,
                        overTerminal = previous?.overTerminal ?: false,
                    ),
                )
                if (current.finished) {
                    when (current.status) {
                        PairingStatusFfi.PAIRED -> {
                            AlphaTelemetry.log(AlphaEventKind.PairSuccess, "pairing=$id")
                            hostAlias = ""
                            refreshHosts()
                        }
                        PairingStatusFfi.FAILED -> AlphaTelemetry.log(
                            AlphaEventKind.PairFailure,
                            "error=${current.error ?: "unknown"}",
                        )
                        else -> Unit
                    }
                    return@launch
                }
            }
        }
    }

    fun connect(host: HostUi) {
        viewModelScope.launch {
            state = state.copy(loading = true, warning = null)
            val session = state.selectedSession.ifBlank { null }
            AlphaTelemetry.log(AlphaEventKind.ConnectAttempt, "host=${host.alias}")
            val result = withContext(Dispatchers.IO) { gateway.connect(host.alias, session) }
            state = result.fold(
                onSuccess = { connection ->
                    AlphaTelemetry.log(
                        AlphaEventKind.ConnectSuccess,
                        "host=${host.alias},status=${connection.status}",
                    )
                    state.copy(loading = false, lastConnection = "${host.alias} is reachable")
                },
                onFailure = { error ->
                    AlphaTelemetry.log(
                        AlphaEventKind.ConnectFailure,
                        "host=${host.alias},error=${error.message ?: "unknown"}",
                    )
                    state.copy(loading = false, warning = error.message ?: "Connection failed")
                },
            )
        }
    }

    fun forget(host: HostUi) {
        viewModelScope.launch {
            val result = withContext(Dispatchers.IO) { gateway.forgetHost(host.alias) }
            if (result.isSuccess) {
                AlphaTelemetry.log(AlphaEventKind.ForgetHost, "host=${host.alias}")
                state = state.copy(
                    info = "Forgot ${host.alias}. Revoke this device on the host with `bmux remote revoke`.",
                )
                refreshHosts()
            } else {
                state = state.copy(warning = result.exceptionOrNull()?.message)
            }
        }
    }

    fun refreshWatching() {
        state = state.copy(watchedHost = gateway.watchedHost())
    }

    fun setReconnectService(host: HostUi, enabled: Boolean) {
        val watched = if (enabled) host.alias else null
        if (enabled) {
            gateway.startReconnectService(host.alias, state.selectedSession.ifBlank { null })
            AlphaTelemetry.log(AlphaEventKind.ReconnectEnabled, "host=${host.alias}")
        } else {
            gateway.stopReconnectService()
            AlphaTelemetry.log(AlphaEventKind.ReconnectDisabled, "host=${host.alias}")
        }
        state = state.copy(watchedHost = watched)
    }

    fun openTerminal(host: HostUi) {
        state = state.copy(activeTerminalHost = host, warning = null)
    }

    fun closeTerminal() {
        state = state.copy(activeTerminalHost = null)
    }

    /** Open saved host [alias]'s terminal, on [session] when given. */
    fun openTerminalFor(alias: String, session: String?) {
        viewModelScope.launch {
            if (state.hosts.none { it.alias == alias }) {
                withContext(Dispatchers.IO) { gateway.listHosts() }
                    .onSuccess { state = state.copy(hosts = it) }
            }
            val host = state.hosts.firstOrNull { it.alias == alias } ?: return@launch
            // The terminal is keyed by host and session: a new session opens a new view.
            state = state.copy(selectedSession = session.orEmpty(), activeTerminalHost = host, warning = null)
        }
    }

    fun openNativeTerminal(host: String, session: String?): Result<NativeTerminalViewFfi> =
        gateway.openNativeTerminal(host, session, fontSize(host))

    /** The text size this host's terminal last used (pinch zoom), in logical points. */
    fun fontSize(host: String): Float = gateway.fontSize(host)

    fun saveFontSize(host: String, size: Float) = gateway.saveFontSize(host, size)

    fun updateSession(value: String) {
        state = state.copy(selectedSession = value)
    }

    override fun onCleared() {
        pairingPoll?.cancel()
        super.onCleared()
    }

    private companion object {
        const val PAIRING_POLL_MS = 250L
    }
}

private class MobileGateway(application: Application) {
    private val context = application.applicationContext
    private val store = SecureStore(context)
    private val ffi = runCatching { MobileApiFfi(mobileStorageDir(context)) }.getOrNull()

    val startupInfo: String = if (ffi != null) {
        "Pair a host: scan the QR code `bmux remote pair` shows on it, or paste its link"
    } else {
        "bmux native library unavailable in this build"
    }

    private fun client(): MobileApiFfi =
        ffi ?: throw IllegalStateException("bmux native library unavailable")

    fun listHosts(): Result<List<HostUi>> = runGatewayCall {
        val health = store.loadHostHealth().associateBy { it.host }
        client().listHosts()
            .map(::mapHost)
            .sortedWith(
                compareByDescending<HostUi> { health[it.alias]?.lastSuccessMs ?: 0L }
                    .thenBy { it.alias.lowercase() },
            )
    }

    fun startPairing(link: String, alias: String?, deviceName: String): Result<PairingUi> =
        runGatewayCall { mapPairing(client().startPairing(link, alias, deviceName)) }

    fun inspectPairingLink(link: String): Result<PendingPairingUi> = runGatewayCall {
        client().inspectPairingLink(link).let {
            PendingPairingUi(link = it.link, hostKey = it.hostKey, savedAlias = it.savedAlias)
        }
    }

    fun pairingState(id: String): Result<PairingUi> =
        runGatewayCall { mapPairing(client().pairingState(id)) }

    fun cancelPairing(id: String): Result<PairingUi> =
        runGatewayCall { mapPairing(client().cancelPairing(id)) }

    fun forgetHost(alias: String): Result<Unit> = runGatewayCall {
        client().forgetHost(alias)
        store.forgetHost(alias)
    }

    fun connect(host: String, session: String?): Result<ConnectionStateFfi> {
        store.saveLastConnectedHost(host)
        val connected = runGatewayCall { client().connect(host, session) }
        store.recordHostHealth(
            host = host,
            success = connected.isSuccess,
            timestampMs = System.currentTimeMillis(),
        )
        return connected
    }

    private val terminalPrefs = context.getSharedPreferences("bmux-terminal", Context.MODE_PRIVATE)

    fun fontSize(host: String): Float = terminalPrefs.getFloat("font:$host", NATIVE_FONT_SIZE)

    fun saveFontSize(host: String, size: Float) {
        terminalPrefs.edit().putFloat("font:$host", size).apply()
    }

    fun openNativeTerminal(host: String, session: String?, fontSize: Float): Result<NativeTerminalViewFfi> =
        runGatewayCall {
            client().openNativeTerminal(host, session, fontSize).also {
                it.setLabel(deviceLabel())
                it.setClipboard(AndroidClipboard(context))
            }
        }

    fun watchedHost(): String? = ConnectionForegroundService.watchedHost(context)

    fun startReconnectService(host: String, session: String?) {
        ConnectionForegroundService.start(context, host, session)
    }

    fun stopReconnectService() {
        ConnectionForegroundService.stop(context)
    }

    private fun mapHost(host: PairedHostFfi): HostUi = HostUi(
        alias = host.alias,
        hostKey = host.hostKey,
        role = when (host.role) {
            PairedHostRoleFfi.FULL -> "full"
            PairedHostRoleFfi.VIEW_ONLY -> "view-only"
            null -> "unknown"
        },
        lastPath = host.lastPath,
    )

    private fun mapPairing(state: PairingStateFfi): PairingUi = PairingUi(
        id = state.id,
        status = state.status,
        phrase = state.phrase,
        error = state.error,
    )

    private fun <T> runGatewayCall(block: () -> T): Result<T> {
        return try {
            Result.success(block())
        } catch (error: Throwable) {
            Result.failure(IllegalStateException(userFacingGatewayMessage(error), error))
        }
    }

    private fun userFacingGatewayMessage(error: Throwable): String {
        val resolved = when (error) {
            is MobileFfiException.InvalidPairingLink -> "not a bmux pairing link: ${error.v1}"
            is MobileFfiException.PairingNotFound -> "pairing is no longer in progress"
            is MobileFfiException.HostNotFound -> "no saved host named ${error.v1}"
            is MobileFfiException.HostStore -> error.v1
            is MobileFfiException.ConnectionFailed -> error.v1
            is MobileFfiException.InvalidArgument -> "invalid argument: ${error.v1}"
            is MobileFfiException.ConnectionNotActive -> "connection not active: ${error.v1}"
            is MobileFfiException.InvalidTerminalSize -> "invalid terminal size"
            is MobileFfiException.TerminalBackendFailure -> error.v1
            else -> error.message
        }
        return resolved?.takeIf { it.isNotBlank() } ?: "unknown error"
    }

}


@Composable
@OptIn(ExperimentalMaterial3Api::class)
private fun MainScreen(vm: MainViewModel) {
    val state = vm.state
    val context = androidx.compose.ui.platform.LocalContext.current
    val notificationPermissions = remember { notificationRuntimePermissions() }
    val notificationPermissionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) { _ -> }

    // An attachment streams every change on the host's screen: in the background, after
    // a grace period for quick app switches, it disconnects; returning reconnects.
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var foreground by remember { mutableStateOf(true) }
    LaunchedEffect(lifecycle) {
        lifecycle.currentStateFlow.collectLatest { current ->
            if (current.isAtLeast(Lifecycle.State.STARTED)) {
                foreground = true
                // The notification's Stop may have ended the watcher meanwhile.
                vm.refreshWatching()
            } else {
                delay(BACKGROUND_DISCONNECT_MS)
                foreground = false
            }
        }
    }

    // Recents shows no snapshot of an open terminal (Android 13 on); the user's own
    // screenshots still work.
    val activity = context as? android.app.Activity
    val terminalOpen = state.activeTerminalHost != null
    LaunchedEffect(activity, terminalOpen) {
        if (activity != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            activity.setRecentsScreenshotEnabled(!terminalOpen)
        }
    }

    // Scan QR: the camera is asked for only when the user taps it.
    var scanning by remember { mutableStateOf(false) }
    val cameraPermissionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted ->
        if (granted) {
            scanning = true
        } else {
            vm.warn("Scanning needs the camera. Paste the pairing link instead, or allow the camera in Settings.")
        }
    }
    val scan = {
        if (ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
            scanning = true
        } else {
            cameraPermissionLauncher.launch(Manifest.permission.CAMERA)
        }
    }
    if (scanning && state.activeTerminalHost == null) {
        BackHandler { scanning = false }
        QrScannerScreen(
            onLink = { link ->
                scanning = false
                vm.pairScanned(link)
            },
            onClose = { scanning = false },
        )
        return
    }

    // The terminal takes the whole screen; it handles its own insets.
    state.activeTerminalHost?.let { activeHost ->
        if (!foreground) return
        // A new host or session is a new attachment: fresh screen state and view.
        key(activeHost.alias, state.selectedSession) {
        NativeTerminalScreen(
            host = activeHost.alias,
            session = state.selectedSession.ifBlank { null },
            fontSize = vm.fontSize(activeHost.alias),
            open = { vm.openNativeTerminal(activeHost.alias, state.selectedSession.ifBlank { null }) },
            onFontSizeChanged = { size -> vm.saveFontSize(activeHost.alias, size) },
            onBack = vm::closeTerminal,
        )
        }
        // A pairing link opened meanwhile asks over the terminal, which stays attached.
        PairingPrompt(vm)
        return
    }

    Scaffold(
        topBar = {
            TopAppBar(title = { Text("bmux") })
        },
    ) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding)
                .padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Text(text = state.info, style = MaterialTheme.typography.bodyMedium)

            val pairing = state.pairing
            val pending = state.pendingPairing
            if (pending != null) {
                PendingPairingCard(
                    pending = pending,
                    alias = vm.hostAlias,
                    onAliasChange = { vm.hostAlias = it },
                    onPair = vm::confirmPendingPairing,
                    onCancel = vm::dismissPendingPairing,
                )
            } else if (pairing == null || pairing.finished) {
                OutlinedTextField(
                    value = vm.pairingLink,
                    onValueChange = { vm.pairingLink = it },
                    modifier = Modifier.fillMaxWidth(),
                    label = { Text("Pairing link") },
                    placeholder = { Text("bmux-pair:...") },
                    visualTransformation = PasswordVisualTransformation(),
                    singleLine = true,
                )
                OutlinedTextField(
                    value = vm.hostAlias,
                    onValueChange = { vm.hostAlias = it },
                    modifier = Modifier.fillMaxWidth(),
                    label = { Text("Save host as (optional)") },
                    singleLine = true,
                )
                Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                    Button(onClick = scan) {
                        Text("Scan QR")
                    }
                    Button(onClick = { vm.startPairing() }) {
                        Text("Pair")
                    }
                    Button(onClick = { vm.refreshHosts() }) {
                        Text("Refresh")
                    }
                }
            }
            pairing?.let {
                PairingCard(
                    pairing = it,
                    onCancel = vm::cancelPairing,
                    onDismiss = vm::dismissPairing,
                )
            }

            OutlinedTextField(
                value = state.selectedSession,
                onValueChange = { vm.updateSession(it) },
                modifier = Modifier.fillMaxWidth(),
                label = { Text("Session or tab (optional)") },
                singleLine = true,
            )

            state.warning?.let {
                Text(text = it, color = MaterialTheme.colorScheme.error)
            }
            if (state.lastConnection.isNotEmpty()) {
                Text(text = state.lastConnection)
            }

            Text(
                text = if (state.loading) "Working..." else "Paired hosts",
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.SemiBold,
            )
            if (!state.loading && state.hosts.isEmpty()) {
                Text(
                    text = "No paired hosts. On the host, run `bmux remote pair`, then scan its code or paste its link above.",
                    style = MaterialTheme.typography.bodySmall,
                )
            }

            LazyColumn(
                modifier = Modifier.fillMaxSize(),
                contentPadding = PaddingValues(bottom = 40.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                items(state.hosts, key = { it.alias }) { host ->
                    HostCard(
                        host = host,
                        watching = state.watchedHost == host.alias,
                        onConnect = { vm.connect(host) },
                        onTerminal = { vm.openTerminal(host) },
                        onForget = { vm.forget(host) },
                        onToggleReconnect = {
                            val watching = state.watchedHost == host.alias
                            if (!watching && !hasAllPermissions(context, notificationPermissions)) {
                                notificationPermissionLauncher.launch(notificationPermissions)
                            } else {
                                vm.setReconnectService(host, !watching)
                            }
                        },
                    )
                }
            }
        }
    }
}

private fun notificationRuntimePermissions(): Array<String> {
    return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
        arrayOf(Manifest.permission.POST_NOTIFICATIONS)
    } else {
        emptyArray()
    }
}

private fun hasAllPermissions(context: Context, permissions: Array<String>): Boolean {
    if (permissions.isEmpty()) {
        return true
    }
    return permissions.all { permission ->
        ContextCompat.checkSelfPermission(context, permission) == PackageManager.PERMISSION_GRANTED
    }
}

/** What an offered pairing link names: the host key to compare, and its saved name if any. */
@Composable
private fun PendingPairingDetails(pending: PendingPairingUi) {
    Text(
        text = pending.savedAlias?.let { "Pair again with $it?" } ?: "Pair with a new host?",
        fontWeight = FontWeight.SemiBold,
    )
    Text("Host key ${pending.shortKey}")
    Text(
        text = "Check that `bmux remote pair` on the host shows the same host key.",
        style = MaterialTheme.typography.bodySmall,
    )
}

@Composable
private fun PendingPairingCard(
    pending: PendingPairingUi,
    alias: String,
    onAliasChange: (String) -> Unit,
    onPair: () -> Unit,
    onCancel: () -> Unit,
) {
    Card(modifier = Modifier.fillMaxWidth()) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            PendingPairingDetails(pending)
            OutlinedTextField(
                value = alias,
                onValueChange = onAliasChange,
                modifier = Modifier.fillMaxWidth(),
                label = { Text("Save host as (optional)") },
                singleLine = true,
            )
            Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                Button(onClick = onPair) { Text("Pair") }
                OutlinedButton(onClick = onCancel) { Text("Cancel") }
            }
        }
    }
}

/**
 * Over an open terminal: an offered pairing link asks here, and a pairing started here shows
 * its progress (the phrase to compare) here, without closing the terminal.
 */
@Composable
private fun PairingPrompt(vm: MainViewModel) {
    val state = vm.state
    val pending = state.pendingPairing
    val pairing = state.pairing?.takeIf { it.overTerminal }
    when {
        pending != null -> AlertDialog(
            onDismissRequest = vm::dismissPendingPairing,
            title = { Text("Pairing link") },
            text = { Column(verticalArrangement = Arrangement.spacedBy(6.dp)) { PendingPairingDetails(pending) } },
            confirmButton = { Button(onClick = vm::confirmPendingPairing) { Text("Pair") } },
            dismissButton = { OutlinedButton(onClick = vm::dismissPendingPairing) { Text("Cancel") } },
        )
        pairing != null -> AlertDialog(
            onDismissRequest = {},
            title = { Text("Pairing") },
            text = { PairingStatusText(pairing) },
            confirmButton = {
                if (pairing.finished) {
                    OutlinedButton(onClick = vm::dismissPairing) { Text("Dismiss") }
                } else {
                    OutlinedButton(onClick = vm::cancelPairing) { Text("Cancel") }
                }
            },
        )
        else -> state.warning?.takeIf { it.startsWith("not a bmux pairing link") }?.let { warning ->
            AlertDialog(
                onDismissRequest = vm::clearWarning,
                text = { Text(warning) },
                confirmButton = { OutlinedButton(onClick = vm::clearWarning) { Text("OK") } },
            )
        }
    }
}

@Composable
private fun PairingCard(pairing: PairingUi, onCancel: () -> Unit, onDismiss: () -> Unit) {
    Card(modifier = Modifier.fillMaxWidth()) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            PairingStatusText(pairing)
            if (pairing.finished) {
                OutlinedButton(onClick = onDismiss) { Text("Dismiss") }
            } else {
                OutlinedButton(onClick = onCancel) { Text("Cancel") }
            }
        }
    }
}

@Composable
private fun PairingStatusText(pairing: PairingUi) {
    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
            pairing.shortKey?.takeIf { !pairing.finished }?.let {
                Text(text = "Host key $it", style = MaterialTheme.typography.bodySmall)
            }
            when (pairing.status) {
                PairingStatusFfi.CONNECTING -> Text("Contacting the host...")
                PairingStatusFfi.AWAITING_APPROVAL -> {
                    Text("Check that the host shows the same phrase, then approve it there:")
                    Text(
                        text = pairing.phrase.orEmpty(),
                        style = MaterialTheme.typography.headlineSmall,
                        fontWeight = FontWeight.SemiBold,
                    )
                }
                PairingStatusFfi.PAIRED -> Text("Paired.")
                PairingStatusFfi.FAILED -> Text(
                    text = "Pairing failed: ${pairing.error ?: "unknown error"}",
                    color = MaterialTheme.colorScheme.error,
                )
                PairingStatusFfi.CANCELLED -> Text("Pairing cancelled.")
            }
    }
}

@Composable
private fun HostCard(
    host: HostUi,
    watching: Boolean,
    onConnect: () -> Unit,
    onTerminal: () -> Unit,
    onForget: () -> Unit,
    onToggleReconnect: () -> Unit,
) {
    Card(modifier = Modifier.fillMaxWidth()) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            Text(text = host.alias, fontWeight = FontWeight.SemiBold)
            Text(
                text = "host key ${host.shortKey} | role ${host.role}" +
                    (host.lastPath?.let { " | last path $it" } ?: ""),
                style = MaterialTheme.typography.bodySmall,
            )
            if (watching) {
                Text(
                    text = "Watching agents: checks once a minute while the app is closed",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.primary,
                )
            }
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(onClick = onTerminal) {
                    Text("Open terminal")
                }
                if (watching) {
                    Button(onClick = onToggleReconnect) { Text("Stop watching") }
                } else {
                    OutlinedButton(onClick = onToggleReconnect) { Text("Watch agents") }
                }
            }
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                // Only checks that the host answers: nothing stays connected.
                OutlinedButton(onClick = onConnect) {
                    Text("Check")
                }
                OutlinedButton(onClick = onForget) {
                    Text("Forget")
                }
            }
        }
    }
}

/** This device's name: what pairing shows the host, and other clients' "sized by" hints. */
fun deviceLabel(): String = listOf(Build.MANUFACTURER, Build.MODEL)
    .filter { !it.isNullOrBlank() }
    .joinToString(" ")
    .ifBlank { "android" }

/** How long the terminal stays attached with the app in the background. */
private const val BACKGROUND_DISCONNECT_MS = 30_000L

/** Terminal text size in logical points; the renderer scales by display density. */
private const val NATIVE_FONT_SIZE = 13f
