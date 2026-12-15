package io.bmux.android.terminal

import android.content.Context
import android.text.InputType
import android.util.Log
import android.view.GestureDetector
import android.view.HapticFeedbackConstants
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.ScaleGestureDetector
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import uniffi.bmux_mobile_ffi.NativeKeyFfi
import uniffi.bmux_mobile_ffi.NativeModifiersFfi
import uniffi.bmux_mobile_ffi.NativePointerActionFfi
import uniffi.bmux_mobile_ffi.NativeTerminalViewFfi
import uniffi.bmux_mobile_ffi.takeNativeSurfaceError

/** Hands an Android [Surface] to the Rust renderer; it becomes an `ANativeWindow` there. */
object NativeSurfaceBridge {
    init {
        System.loadLibrary("bmux_mobile_ffi")
    }

    /** False means the hand-over failed; `takeNativeSurfaceError()` says why. */
    @JvmStatic
    external fun attachSurface(viewId: Long, surface: Surface, width: Int, height: Int, scale: Float): Boolean
}

/**
 * The bmux attach client drawn natively: Rust renders every frame straight into this
 * view's surface. The view owns the surface's lifetime (hand over, resize, take back
 * before Android destroys it) and turns keyboard and IME input into terminal input.
 */
class NativeTerminalView(
    context: Context,
    private val terminal: NativeTerminalViewFfi,
    initialFontSize: Float,
    private val onFontSizeChanged: (Float) -> Unit,
    private val onError: (String) -> Unit,
) : SurfaceView(context), SurfaceHolder.Callback {
    private var attached = false

    /** Ctrl/Alt latched by the extra-keys row, applied to the next key or character. */
    var sticky = NativeModifiersFfi(shift = false, control = false, alt = false, meta = false)
        set(value) {
            field = value
            onStickyChanged(value)
        }

    /** Told whenever [sticky] changes (the extra-keys row shows it). */
    var onStickyChanged: (NativeModifiersFfi) -> Unit = {}

    /** Text size in logical points, as last applied. */
    private var fontSize = initialFontSize

    // Pinching zooms the text: each half point applies at once, the end is remembered.
    private val pinch = ScaleGestureDetector(
        context,
        object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
            override fun onScale(detector: ScaleGestureDetector): Boolean {
                val target = fontSize * detector.scaleFactor
                // Returning false keeps accumulating the scale until a step is worth it.
                if (kotlin.math.abs(target - fontSize) < FONT_STEP) return false
                runCatching { terminal.setFontSize(target) }
                    .onSuccess { fontSize = it }
                    .onFailure { Log.w(TAG, "zoom failed", it) }
                return true
            }

            override fun onScaleEnd(detector: ScaleGestureDetector) = onFontSizeChanged(fontSize)
        },
    )

    /** A long press started a selection: the finger's moves drag it until it lifts. */
    private var selecting = false

    private val gestures = GestureDetector(
        context,
        object : GestureDetector.SimpleOnGestureListener() {
            override fun onDown(e: MotionEvent): Boolean = true

            // A tap on a web or mail link (OSC 8) opens it. Any other tap clicks the
            // cell under the finger (focusing that pane, or a click in a
            // mouse-aware program) and brings up the keyboard.
            override fun onSingleTapUp(e: MotionEvent): Boolean {
                val link = runCatching { terminal.linkAt(e.x.toDouble(), e.y.toDouble()) }.getOrNull()
                if (link != null && openLink(link)) return true
                pointer(e.x, e.y, NativePointerActionFfi.Press)
                pointer(e.x, e.y, NativePointerActionFfi.Release)
                showKeyboard()
                return true
            }

            // A long press starts selecting text from that cell; lifting copies it.
            override fun onLongPress(e: MotionEvent) {
                selecting = true
                performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
                pointer(e.x, e.y, NativePointerActionFfi.Press)
            }

            // A drag scrolls; a finger moving down shows earlier content.
            override fun onScroll(
                e1: MotionEvent?,
                e2: MotionEvent,
                distanceX: Float,
                distanceY: Float,
            ): Boolean {
                pointer(
                    e2.x,
                    e2.y,
                    NativePointerActionFfi.Scroll(x = -distanceX.toDouble(), y = -distanceY.toDouble()),
                )
                return true
            }
        },
    )

    init {
        holder.addCallback(this)
        isFocusable = true
        isFocusableInTouchMode = true
    }

    override fun surfaceCreated(holder: SurfaceHolder) = Unit

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        if (width <= 0 || height <= 0) return
        if (!attached) {
            val scale = resources.displayMetrics.density
            attached = NativeSurfaceBridge.attachSurface(
                terminal.id().toLong(),
                holder.surface,
                width,
                height,
                scale,
            )
            if (!attached) {
                val error = takeNativeSurfaceError() ?: "surface hand-over failed"
                Log.e(TAG, error)
                onError(error)
            }
        } else {
            runCatching { terminal.resizeSurface(width.toUInt(), height.toUInt()) }
                .onFailure { Log.w(TAG, "resize failed", it) }
        }
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        // The renderer must let go before this returns; Android destroys the surface next.
        terminal.detachSurface()
        attached = false
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (event.actionMasked == MotionEvent.ACTION_UP) performClick()
        pinch.onTouchEvent(event)
        // Two fingers zoom; they neither scroll nor select.
        if (pinch.isInProgress || event.pointerCount > 1) return true
        if (selecting) {
            when (event.actionMasked) {
                MotionEvent.ACTION_MOVE -> pointer(event.x, event.y, NativePointerActionFfi.Drag)
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    pointer(event.x, event.y, NativePointerActionFfi.Release)
                    selecting = false
                }
            }
            return true
        }
        return gestures.onTouchEvent(event) || super.onTouchEvent(event)
    }

    /** Paste the clipboard into the session. */
    fun paste() {
        runCatching { terminal.paste() }.onFailure { Log.w(TAG, "paste failed", it) }
    }

    fun showKeyboard() {
        requestFocus()
        context.getSystemService(InputMethodManager::class.java)
            ?.showSoftInput(this, InputMethodManager.SHOW_IMPLICIT)
    }

    /** A named key from the extra-keys row, with any latched modifiers. */
    fun pressKey(key: NativeKeyFfi) {
        runCatching { terminal.sendKey(key, consumeSticky(NO_MODIFIERS)) }
            .onFailure { Log.w(TAG, "input failed", it) }
    }

    /** Text from the extra-keys row; one character takes any latched modifiers. */
    fun typeText(text: String) = commit(text)

    private fun openLink(uri: String): Boolean =
        runCatching {
            context.startActivity(
                android.content.Intent(android.content.Intent.ACTION_VIEW, android.net.Uri.parse(uri))
                    .addCategory(android.content.Intent.CATEGORY_BROWSABLE)
                    .addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK),
            )
        }.onFailure { Log.w(TAG, "no app opens $uri", it) }.isSuccess

    private fun pointer(x: Float, y: Float, action: NativePointerActionFfi) {
        runCatching { terminal.pointer(x.toDouble(), y.toDouble(), action) }
            .onFailure { Log.w(TAG, "pointer failed", it) }
    }

    private fun consumeSticky(modifiers: NativeModifiersFfi): NativeModifiersFfi {
        val latched = sticky
        if (latched.control || latched.alt) sticky = NO_MODIFIERS
        return NativeModifiersFfi(
            shift = modifiers.shift,
            control = modifiers.control || latched.control,
            alt = modifiers.alt || latched.alt,
            meta = modifiers.meta,
        )
    }

    private fun commit(text: String) {
        val latched = sticky
        val result = if ((latched.control || latched.alt) && text.codePointCount(0, text.length) == 1) {
            runCatching { terminal.sendCharacter(text, consumeSticky(NO_MODIFIERS)) }
        } else {
            runCatching { terminal.sendText(text) }
        }
        result.onFailure { Log.w(TAG, "input failed", it) }
    }

    override fun performClick(): Boolean = super.performClick()

    override fun onCheckIsTextEditor(): Boolean = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        // A terminal: no suggestions, autocorrect or fullscreen extract UI, and nothing typed
        // (commands, passwords at a prompt) learned into the keyboard's dictionary or history.
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or
            InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD or
            InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or
            EditorInfo.IME_FLAG_NO_FULLSCREEN or
            EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
        return TerminalInputConnection()
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean =
        sendKeyEvent(event) || super.onKeyDown(keyCode, event)

    private fun sendKeyEvent(event: KeyEvent): Boolean {
        if (event.action != KeyEvent.ACTION_DOWN) return false
        val modifiers = NativeModifiersFfi(
            shift = event.isShiftPressed,
            control = event.isCtrlPressed,
            alt = event.isAltPressed,
            meta = event.isMetaPressed,
        )
        val named = namedKey(event.keyCode)
        val result = when {
            named != null -> runCatching { terminal.sendKey(named, consumeSticky(modifiers)) }
            event.isCtrlPressed || event.isAltPressed -> {
                val character = event.getUnicodeChar(0)
                if (character == 0) return false
                runCatching { terminal.sendCharacter(character.toChar().toString(), consumeSticky(modifiers)) }
            }
            else -> {
                val character = event.unicodeChar
                if (character == 0) return false
                commit(String(Character.toChars(character)))
                Result.success(Unit)
            }
        }
        result.onFailure { Log.w(TAG, "input failed", it) }
        return true
    }

    private inner class TerminalInputConnection : BaseInputConnection(this@NativeTerminalView, false) {
        override fun commitText(text: CharSequence, newCursorPosition: Int): Boolean {
            commit(text.toString())
            return true
        }

        override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
            repeat(beforeLength.coerceAtLeast(1)) {
                runCatching { terminal.sendKey(NativeKeyFfi.Backspace, NO_MODIFIERS) }
            }
            return true
        }

        override fun sendKeyEvent(event: KeyEvent): Boolean =
            this@NativeTerminalView.sendKeyEvent(event) || super.sendKeyEvent(event)
    }

    private companion object {
        const val TAG = "BmuxNativeTerminal"
        const val FONT_STEP = 0.5f
        val NO_MODIFIERS = NativeModifiersFfi(shift = false, control = false, alt = false, meta = false)

        fun namedKey(keyCode: Int): NativeKeyFfi? = when (keyCode) {
            KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> NativeKeyFfi.Enter
            KeyEvent.KEYCODE_TAB -> NativeKeyFfi.Tab
            KeyEvent.KEYCODE_DEL -> NativeKeyFfi.Backspace
            KeyEvent.KEYCODE_FORWARD_DEL -> NativeKeyFfi.Delete
            KeyEvent.KEYCODE_ESCAPE -> NativeKeyFfi.Escape
            KeyEvent.KEYCODE_DPAD_UP -> NativeKeyFfi.Up
            KeyEvent.KEYCODE_DPAD_DOWN -> NativeKeyFfi.Down
            KeyEvent.KEYCODE_DPAD_LEFT -> NativeKeyFfi.Left
            KeyEvent.KEYCODE_DPAD_RIGHT -> NativeKeyFfi.Right
            KeyEvent.KEYCODE_MOVE_HOME -> NativeKeyFfi.Home
            KeyEvent.KEYCODE_MOVE_END -> NativeKeyFfi.End
            KeyEvent.KEYCODE_PAGE_UP -> NativeKeyFfi.PageUp
            KeyEvent.KEYCODE_PAGE_DOWN -> NativeKeyFfi.PageDown
            KeyEvent.KEYCODE_INSERT -> NativeKeyFfi.Insert
            in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 ->
                NativeKeyFfi.Function((keyCode - KeyEvent.KEYCODE_F1 + 1).toUByte())
            else -> null
        }
    }
}
