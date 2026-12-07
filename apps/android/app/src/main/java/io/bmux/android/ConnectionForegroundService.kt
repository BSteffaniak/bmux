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
 * agent's session. Unreachable hosts are retried with capped backoff.
 */
class ConnectionForegroundService : Service() {
    private val scope = CoroutineScope(Dispatchers.IO)
    private var reconnectJob: Job? = null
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

        val action = intent?.action ?: ACTION_START
        if (action == ACTION_STOP) {
            reconnectJob?.cancel()
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
            return START_NOT_STICKY
        }

        val host = intent?.getStringExtra(EXTRA_HOST)
        startForeground(STATUS_NOTIFICATION, buildStatus("Connecting to ${host ?: "host"}"))
        startWatching(host)
        return START_STICKY
    }

    /** Poll [host]'s agents; while it is unreachable, retry with capped backoff. */
    private fun startWatching(host: String?) {
        val alias = host ?: return
        reconnectJob?.cancel()
        reconnectJob = scope.launch {
            val backoff = ReconnectBackoff()
            while (isActive) {
                val client = ffi
                val result = if (client != null) {
                    runCatching { client.pollAgentAlerts(alias) }
                } else {
                    Result.failure(IllegalStateException("bmux native library unavailable"))
                }
                result.fold(
                    onSuccess = { alerts ->
                        backoff.reset()
                        notifyStatus("Watching agents on $alias")
                        alerts.forEach { postAlert(alias, it) }
                        delay(POLL_MS)
                    },
                    onFailure = { error ->
                        notifyStatus("Can't reach $alias: ${error.message ?: "unknown error"}")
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

    private fun notifyStatus(text: String) {
        getSystemService(NotificationManager::class.java).notify(STATUS_NOTIFICATION, buildStatus(text))
    }

    private fun buildStatus(text: String): Notification =
        NotificationCompat.Builder(this, STATUS_CHANNEL)
            .setContentTitle("bmux")
            .setContentText(text)
            .setSmallIcon(android.R.drawable.stat_sys_data_bluetooth)
            .setOngoing(true)
            .build()

    override fun onDestroy() {
        reconnectJob?.cancel()
        super.onDestroy()
    }

    companion object {
        private const val STATUS_CHANNEL = "bmux_connection"
        private const val AGENTS_CHANNEL = "bmux_agents"
        private const val STATUS_NOTIFICATION = 1
        private const val POLL_MS = 5_000L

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
            val intent = createStopIntent(context)
            context.startService(intent)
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
