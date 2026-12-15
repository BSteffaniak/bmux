package io.bmux.android

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.graphics.BitmapFactory
import android.util.Log
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.NotFoundException
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.RGBLuminanceSource
import com.google.zxing.ReaderException
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Reads QR codes from camera frames (or any grayscale image). ZXing's pure-Java reader: no
 * native code, no Google Play services, and it reads inverted codes, which is how a terminal
 * with a dark background draws `bmux remote pair`'s code.
 */
object QrDecoder {
    private val hints = mapOf(
        DecodeHintType.POSSIBLE_FORMATS to listOf(BarcodeFormat.QR_CODE),
        DecodeHintType.TRY_HARDER to true,
    )

    /** The text of the QR code in an 8-bit grayscale image, or null when none is found. */
    fun decode(luma: ByteArray, rowStride: Int, width: Int, height: Int): String? =
        decode(PlanarYUVLuminanceSource(luma, rowStride, height, 0, 0, width, height, false))

    /** The text of the QR code in ARGB [pixels], or null when none is found. */
    fun decodeArgb(pixels: IntArray, width: Int, height: Int): String? =
        decode(RGBLuminanceSource(width, height, pixels))

    /** The code in [source], or in its inverse (light modules on dark: a dark terminal's code). */
    private fun decode(source: com.google.zxing.LuminanceSource): String? =
        decodeAsIs(source) ?: decodeAsIs(source.invert())

    private fun decodeAsIs(source: com.google.zxing.LuminanceSource): String? {
        val reader = QRCodeReader()
        return try {
            reader.decode(BinaryBitmap(HybridBinarizer(source)), hints).text
        } catch (_: NotFoundException) {
            null
        } catch (_: ReaderException) {
            null
        } finally {
            reader.reset()
        }
    }

    /** A camera frame's luminance (its Y plane) read for a QR code. */
    fun decode(image: ImageProxy): String? {
        val plane = image.planes[0]
        val buffer = plane.buffer
        val bytes = ByteArray(buffer.remaining())
        buffer.get(bytes)
        return decode(bytes, plane.rowStride, image.width, image.height)
    }
}

/**
 * The camera's view, looking for a pairing QR code. The first pairing link found is handed to
 * [onLink] (once); a code that is not one says so and scanning goes on. The caller asks for
 * the camera permission before showing this.
 */
@Composable
fun QrScannerScreen(onLink: (String) -> Unit, onClose: () -> Unit) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val currentOnLink by rememberUpdatedState(onLink)
    var hint by remember { mutableStateOf("Point the camera at the QR code `bmux remote pair` shows") }
    val delivered = remember { AtomicBoolean(false) }
    val deliver: (String) -> Unit = { text ->
        if (isPairingLink(text)) {
            if (delivered.compareAndSet(false, true)) currentOnLink(text)
        } else {
            hint = "That code is not a bmux pairing link"
        }
    }

    Box(modifier = Modifier.fillMaxSize().background(Color.Black)) {
        val camera = remember { CameraBinding() }
        DisposableEffect(camera) { onDispose { camera.release() } }
        AndroidView(
            modifier = Modifier.fillMaxSize(),
            factory = { viewContext ->
                PreviewView(viewContext).also { previewView ->
                    camera.bind(context, lifecycleOwner, previewView) { text ->
                        ContextCompat.getMainExecutor(context).execute { deliver(text) }
                    }
                }
            },
        )
        Column(
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .fillMaxWidth()
                .safeDrawingPadding()
                .background(Color.Black.copy(alpha = 0.6f))
                .padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text(text = hint, color = Color.White, style = MaterialTheme.typography.bodyMedium)
            Button(onClick = onClose) { Text("Cancel") }
        }
    }

    if (BuildConfig.DEBUG) ScanImageForTesting(deliver)
}

/** The camera bound to the scanner's preview and frame analysis, until [release]. */
private class CameraBinding {
    private val executor = Executors.newSingleThreadExecutor()
    private var provider: ProcessCameraProvider? = null
    private var released = false

    fun bind(
        context: Context,
        lifecycleOwner: androidx.lifecycle.LifecycleOwner,
        previewView: PreviewView,
        onText: (String) -> Unit,
    ) {
        val providerFuture = ProcessCameraProvider.getInstance(context)
        providerFuture.addListener(
            {
                if (released) return@addListener
                val provider = runCatching { providerFuture.get() }.getOrElse {
                    Log.w(SCANNER_TAG, "camera unavailable", it)
                    return@addListener
                }
                this.provider = provider
                val preview = Preview.Builder().build().also { it.surfaceProvider = previewView.surfaceProvider }
                val analysis = ImageAnalysis.Builder()
                    .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                    .build()
                analysis.setAnalyzer(executor) { image ->
                    image.use { frame -> QrDecoder.decode(frame)?.let(onText) }
                }
                // The back camera, or any camera where there is none (some tablets, emulators).
                val bound = listOf(CameraSelector.DEFAULT_BACK_CAMERA, CameraSelector.Builder().build())
                    .any { selector ->
                        runCatching {
                            provider.unbindAll()
                            provider.bindToLifecycle(lifecycleOwner, selector, preview, analysis)
                        }.isSuccess
                    }
                if (!bound) Log.w(SCANNER_TAG, "could not start the camera")
            },
            ContextCompat.getMainExecutor(context),
        )
    }

    fun release() {
        released = true
        provider?.unbindAll()
        executor.shutdown()
    }
}

/**
 * Debug builds only, for emulators without a camera to aim:
 * `adb shell am broadcast -a io.bmux.android.SCAN_IMAGE --es path FILE` reads the QR code in
 * image FILE (in the app's external files directory) through the same decoder camera frames
 * use (scripts/android.sh scan FILE). Only senders holding DUMP (the shell, the system) may
 * send it.
 */
@Composable
private fun ScanImageForTesting(deliver: (String) -> Unit) {
    val context = LocalContext.current
    val currentDeliver by rememberUpdatedState(deliver)
    DisposableEffect(Unit) {
        val receiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context, intent: Intent) {
                val name = intent.getStringExtra("path") ?: return
                val dir = context.getExternalFilesDir(null) ?: return
                val file = java.io.File(dir, java.io.File(name).name)
                val bitmap = BitmapFactory.decodeFile(file.absolutePath)
                if (bitmap == null) {
                    Log.w(SCANNER_TAG, "no image at ${file.absolutePath}")
                    return
                }
                val pixels = IntArray(bitmap.width * bitmap.height)
                bitmap.getPixels(pixels, 0, bitmap.width, 0, 0, bitmap.width, bitmap.height)
                val text = QrDecoder.decodeArgb(pixels, bitmap.width, bitmap.height)
                Log.i(SCANNER_TAG, if (text == null) "no code in ${file.name}" else "read a code from ${file.name}")
                text?.let(currentDeliver)
            }
        }
        ContextCompat.registerReceiver(
            context,
            receiver,
            IntentFilter(SCAN_IMAGE_ACTION),
            android.Manifest.permission.DUMP,
            null,
            ContextCompat.RECEIVER_EXPORTED,
        )
        onDispose { context.unregisterReceiver(receiver) }
    }
}

private const val SCAN_IMAGE_ACTION = "io.bmux.android.SCAN_IMAGE"
private const val SCANNER_TAG = "BmuxScanner"
