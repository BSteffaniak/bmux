package io.bmux.android.terminal

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.widget.Toast
import uniffi.bmux_mobile_ffi.NativeClipboardFfi

/**
 * The terminal's clipboard: bmux copies a selection here when the drag that made it
 * lifts, and pastes from here. Called on the attachment's thread.
 */
class AndroidClipboard(context: Context) : NativeClipboardFfi {
    private val context = context.applicationContext
    private val clipboard = this.context.getSystemService(ClipboardManager::class.java)
    private val main = Handler(Looper.getMainLooper())

    override fun writeText(text: String): Boolean {
        val manager = clipboard ?: return false
        return runCatching {
            manager.setPrimaryClip(ClipData.newPlainText("bmux", text))
            // Android 13 and newer confirm copies itself.
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
                main.post { Toast.makeText(context, "Copied", Toast.LENGTH_SHORT).show() }
            }
        }.isSuccess
    }

    override fun readText(): String? =
        runCatching {
            clipboard?.primaryClip
                ?.takeIf { it.itemCount > 0 }
                ?.getItemAt(0)
                ?.coerceToText(context)
                ?.toString()
        }.getOrNull()
}
