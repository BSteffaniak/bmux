package io.bmux.android

import androidx.test.ext.junit.runners.AndroidJUnit4
import com.google.zxing.BarcodeFormat
import com.google.zxing.qrcode.QRCodeWriter
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class QrDecoderTest {
    private val link = "https://bmux.dev/p#aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaq"

    /** [text]'s QR code, 6 pixels a module, as ARGB pixels; [inverted] draws light on dark. */
    private fun code(text: String, inverted: Boolean = false): Triple<IntArray, Int, Int> {
        val matrix = QRCodeWriter().encode(text, BarcodeFormat.QR_CODE, 0, 0)
        val scale = 6
        val width = matrix.width * scale
        val height = matrix.height * scale
        val pixels = IntArray(width * height) { index ->
            val dark = matrix.get((index % width) / scale, (index / width) / scale) != inverted
            if (dark) 0xFF000000.toInt() else 0xFFFFFFFF.toInt()
        }
        return Triple(pixels, width, height)
    }

    @Test
    fun readsAPairingCodeInBothColorings() {
        for (inverted in listOf(false, true)) {
            val (pixels, width, height) = code(link, inverted)
            assertEquals("inverted=$inverted", link, QrDecoder.decodeArgb(pixels, width, height))
        }
    }

    @Test
    fun readsGrayscaleFrames() {
        val (pixels, width, height) = code(link)
        val luma = ByteArray(pixels.size) { (pixels[it] and 0xFF).toByte() }
        assertEquals(link, QrDecoder.decode(luma, width, width, height))
    }

    @Test
    fun findsNothingInABlankFrame() {
        assertNull(QrDecoder.decode(ByteArray(64 * 64) { 0x7F }, 64, 64, 64))
    }

    @Test
    fun onlyPairingLinksAreTaken() {
        assert(isPairingLink(link))
        assert(isPairingLink("bmux-pair:aeaq"))
        assert(!isPairingLink("https://bmux.dev/q#aeaq"))
        assert(!isPairingLink("https://example.com/p#aeaq"))
    }
}
