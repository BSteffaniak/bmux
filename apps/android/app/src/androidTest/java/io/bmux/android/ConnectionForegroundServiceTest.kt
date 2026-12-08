package io.bmux.android

import androidx.test.core.app.ApplicationProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class ConnectionForegroundServiceTest {
    @Test
    fun startAndStopActionsCanBeIssued() {
        val context = ApplicationProvider.getApplicationContext<android.content.Context>()
        val component = context.startForegroundService(
            ConnectionForegroundService.createStartIntent(context, "desktop", "main"),
        )
        assertNotNull(component)

        val stopComponent = context.startService(ConnectionForegroundService.createStopIntent(context))
        assertNotNull(stopComponent)
    }

    @Test
    fun theWatchedHostIsSavedUntilStopped() {
        val context = ApplicationProvider.getApplicationContext<android.content.Context>()
        ConnectionForegroundService.start(context, "desktop", null)
        val deadline = System.currentTimeMillis() + 5_000
        while (ConnectionForegroundService.watchedHost(context) == null && System.currentTimeMillis() < deadline) {
            Thread.sleep(50)
        }
        // A restart by the system resumes this host.
        assertEquals("desktop", ConnectionForegroundService.watchedHost(context))

        ConnectionForegroundService.stop(context)
        assertNull(ConnectionForegroundService.watchedHost(context))
    }

    @Test
    fun reconnectBackoffGrowsAndResets() {
        val backoff = ReconnectBackoff(initialMs = 1_000, maxMs = 8_000)
        assertEquals(1_000, backoff.nextDelayMs())
        assertEquals(2_000, backoff.nextDelayMs())
        assertEquals(4_000, backoff.nextDelayMs())
        assertEquals(8_000, backoff.nextDelayMs())
        assertEquals(8_000, backoff.nextDelayMs())
        backoff.reset()
        assertEquals(1_000, backoff.nextDelayMs())
    }
}
