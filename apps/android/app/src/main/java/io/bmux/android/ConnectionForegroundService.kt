package io.bmux.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import uniffi.bmux_mobile_ffi.AgentAlertFfi
import uniffi.bmux_mobile_ffi.AgentAlertKindFfi
import uniffi.bmux_mobile_ffi.MobileApiFfi

/**
 * Watches a paired host's coding agents while the app is in the background: an
 * agent that needs the user (blocked on a question or an approval), or one that
 * finished its work, becomes a notification that opens the host's terminal on that
 * agent's session.
 *
 * It checks once a minute over a fresh connection and holds nothing open in
 * between: an open connection exchanges keep-alives every few seconds, which keeps
 * the phone's radio awake. Unreachable hosts are retried with capped backoff. The
 * watched host is saved, so a restart after the system stopped the app resumes it,
 * and the ongoing notification's Stop ends it.
 */
class ConnectionForegroundService : Service() {
    private val scope = CoroutineScope(Dispatchers.IO)
    private var reconnectJob: Job? = null
    private var shownStatus: String? = null

    /** Set once stopping: a check still finishing must not post the status again. */
    private var stopped = false
    private val ffi by lazy { runCatching { MobileApiFfi(mobileStorageDir(this)) }.getOrNull() }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val manager = getSystemService(NotificationManager::class.java)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            manager.createNotificationChannel(
                NotificationChannel(STATUS_CHANNEL, "bmux connection", NotificationManager.IMPORTANCE_LOW),
            )
            manager.createNotificationChannel(
                NotificationChannel(AGENTS_CHANNEL, "Agents", NotificationManager.IMPORTANCE_HIGH).apply {
                    description = "An agent needs you, or finished its work"
                },
            )
        }

        // A null intent is the system restarting the service: resume the saved host.
        val action = intent?.action ?: ACTION_START
        val host = intent?.getStringExtra(EXTRA_HOST) ?: watchedHost(this)
        if (action == ACTION_STOP || host == null) {
            saveWatchedHost(this, null)
            synchronized(this) { stopped = true }
            reconnectJob?.cancel()
            // A service started with startForegroundService must enter the foreground
            // before it may stop, or the system ends the app.
            runCatching { startForeground(STATUS_NOTIFICATION, buildStatus("Stopping", null)) }
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
            return START_NOT_STICKY
        }

        saveWatchedHost(this, host)
        synchronized(this) {
            stopped = false
            shownStatus = null
        }
        val foreground = runCatching {
            startForeground(STATUS_NOTIFICATION, buildStatus("Watching agents on $host", host))
        }
        if (foreground.isFailure) {
            // The system may refuse a restart from the background; the app resumes it when opened.
            stopSelf()
            return START_NOT_STICKY
        }
        startWatching(host)
        return START_STICKY
    }

    /** Check [host]'s agents every minute; while it is unreachable, retry with capped backoff. */
    private fun startWatching(host: String) {
        reconnectJob?.cancel()
        reconnectJob = scope.launch {
            val backoff = ReconnectBackoff(initialMs = RETRY_INITIAL_MS, maxMs = RETRY_MAX_MS)
            while (isActive) {
                val client = ffi
                val result = if (client != null) {
                    runCatching { client.pollAgentAlerts(host) }
                } else {
                    Result.failure(IllegalStateException("bmux native library unavailable"))
                }
                result.fold(
                    onSuccess = { alerts ->
                        backoff.reset()
                        notifyStatus("Watching agents on $host", host)
                        alerts.forEach { postAlert(host, it) }
                        delay(POLL_MS)
                    },
                    onFailure = { error ->
                        notifyStatus("Can't reach $host: ${error.message ?: "unknown error"}", host)
                        delay(backoff.nextDelayMs())
                    },
                )
            }
        }
    }

    private fun postAlert(host: String, alert: AgentAlertFfi) {
        val title = when (alert.kind) {
            AgentAlertKindFfi.NEEDS_YOU -> "${alert.agent} needs you"
            AgentAlertKindFfi.FINISHED -> "${alert.agent} finished"
        }
        val open = PendingIntent.getActivity(
            this,
            alert.paneId.hashCode(),
            MainActivity.openTerminalIntent(this, host, alert.sessionId),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val notification = NotificationCompat.Builder(this, AGENTS_CHANNEL)
            .setContentTitle(title)
            .setContentText(alert.message ?: "on $host")
            .setSubText(host)
            .setStyle(NotificationCompat.BigTextStyle().bigText(alert.message ?: "on $host"))
            .setSmallIcon(android.R.drawable.stat_notify_chat)
            .setPriority(NotificationCompat.PRIORITY_HIGH)
            .setCategory(NotificationCompat.CATEGORY_MESSAGE)
            .setContentIntent(open)
            .setAutoCancel(true)
            .build()
        // One notification per pane: a newer alert replaces an older one.
        runCatching {
            getSystemService(NotificationManager::class.java).notify(alert.paneId.hashCode(), notification)
        }
    }

    /** Replace the ongoing notification's text, only when it changed. */
    @Synchronized
    private fun notifyStatus(text: String, host: String) {
        if (stopped || text == shownStatus) return
        shownStatus = text
        getSystemService(NotificationManager::class.java).notify(STATUS_NOTIFICATION, buildStatus(text, host))
    }

    private fun buildStatus(text: String, host: String?): Notification {
        val builder = NotificationCompat.Builder(this, STATUS_CHANNEL)
            .setContentTitle(text)
            .setContentText("Checks once a minute. Stop to end it.")
            .setSmallIcon(android.R.drawable.stat_notify_sync_noanim)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setContentIntent(
                PendingIntent.getActivity(
                    this,
                    0,
                    Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
                    PendingIntent.FLAG_IMMUTABLE,
                ),
            )
        if (host != null) {
            builder.addAction(
                0,
                "Stop",
                PendingIntent.getService(this, 0, createStopIntent(this), PendingIntent.FLAG_IMMUTABLE),
            )
        }
        return builder.build()
    }

    override fun onDestroy() {
        synchronized(this) { stopped = true }
        reconnectJob?.cancel()
        getSystemService(NotificationManager::class.java).cancel(STATUS_NOTIFICATION)
        super.onDestroy()
    }

    companion object {
        private const val STATUS_CHANNEL = "bmux_connection"
        private const val AGENTS_CHANNEL = "bmux_agents"
        private const val STATUS_NOTIFICATION = 1
        private const val POLL_MS = 60_000L
        private const val RETRY_INITIAL_MS = 15_000L
        private const val RETRY_MAX_MS = 5 * 60_000L
        private const val PREFS = "bmux-watch"
        private const val PREF_HOST = "host"

        const val ACTION_START = "io.bmux.android.RECONNECT_START"
        const val ACTION_STOP = "io.bmux.android.RECONNECT_STOP"
        const val EXTRA_HOST = "host"
        const val EXTRA_SESSION = "session"

        fun createStartIntent(context: Context, host: String, session: String?): Intent {
            return Intent(context, ConnectionForegroundService::class.java)
                .setAction(ACTION_START)
                .putExtra(EXTRA_HOST, host)
                .putExtra(EXTRA_SESSION, session)
        }

        fun createStopIntent(context: Context): Intent {
            return Intent(context, ConnectionForegroundService::class.java)
                .setAction(ACTION_STOP)
        }

        fun start(context: Context, host: String, session: String?) {
            val intent = createStartIntent(context, host, session)
            context.startForegroundService(intent)
        }

        fun stop(context: Context) {
            saveWatchedHost(context, null)
            // Through onStartCommand, not stopService: a start still pending must
            // reach startForeground before the service may stop, or the system
            // ends the app.
            runCatching { context.startService(createStopIntent(context)) }
        }

        /** The host being watched, or null when watching is off. */
        fun watchedHost(context: Context): String? =
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getString(PREF_HOST, null)

        private fun saveWatchedHost(context: Context, host: String?) {
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().apply {
                if (host == null) remove(PREF_HOST) else putString(PREF_HOST, host)
            }.apply()
        }
    }
}

class ReconnectBackoff(
    private val initialMs: Long = 1_000L,
    private val maxMs: Long = 60_000L,
) {
    private var currentMs = initialMs

    fun nextDelayMs(): Long {
        val next = currentMs
        currentMs = (currentMs * 2).coerceAtMost(maxMs)
        return next
    }

    fun reset() {
        currentMs = initialMs
    }
}
