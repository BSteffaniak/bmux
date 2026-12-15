package io.bmux.android

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import androidx.test.core.app.ApplicationProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class OpenTerminalIntentTest {
    private val context = ApplicationProvider.getApplicationContext<Context>()

    @Test
    fun notificationIntentsOpenTheTerminal() {
        val intent = MainActivity.openTerminalIntent(context, "desk", "main")
        assertEquals("io.bmux.android.OpenTerminal", intent.component?.className)
        assertEquals("desk" to "main", MainActivity.terminalOf(intent))
        // The alias resolves to MainActivity, and is not exported.
        val info = context.packageManager.getActivityInfo(intent.component!!, 0)
        assertEquals(MainActivity::class.java.name, info.targetActivity)
        assertEquals(false, info.exported)
    }

    @Test
    fun theSameActionSentStraightToMainActivityIsIgnored() {
        // What any other app can send: MainActivity is exported.
        val forged = Intent("io.bmux.android.OPEN_TERMINAL")
            .setComponent(ComponentName(context, MainActivity::class.java))
            .putExtra("host", "desk")
        assertNull(MainActivity.terminalOf(forged))
    }
}
