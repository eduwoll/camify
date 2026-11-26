package com.camify.app

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.ImageFormat
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.media.Image
import android.media.ImageReader
import android.os.Handler
import android.os.HandlerThread
import android.os.Looper
import android.util.Range
import java.nio.ByteBuffer
import java.util.Arrays

/**
 * Camera2 -> ImageReader YUV_420_888 -> NV12 compacto -> FrameSender.
 * Sem encoder: menor latência em USB 2.0.
 */
class RawCapture(
    private val context: Context,
    private val cameraId: String,
    private val mode: Mode,
    private val sender: FrameSender,
    private val onError: (String) -> Unit
) : VideoSource {

    private val mainHandler = Handler(Looper.getMainLooper())

    @Volatile private var running = false
    private var cameraThread: HandlerThread? = null
    private var handler: Handler? = null
    private var cameraDevice: CameraDevice? = null
    private var session: CameraCaptureSession? = null
    private var reader: ImageReader? = null

    private var fpsRange: Range<Int> = Range(mode.fps, mode.fps)
    private var afMode: Int = CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO
    private var antibanding: Int = CaptureRequest.CONTROL_AE_ANTIBANDING_MODE_AUTO

    @Synchronized
    override fun start() {
        if (running) return
        running = true
        try {
            val thread = HandlerThread("camify-raw").apply { start() }
            cameraThread = thread
            val cameraHandler = Handler(thread.looper)
            handler = cameraHandler

            val imageReader = ImageReader.newInstance(
                mode.w, mode.h, ImageFormat.YUV_420_888, 3
            )
            reader = imageReader
            imageReader.setOnImageAvailableListener({ r -> onImageAvailable(r) }, cameraHandler)

            openCamera(cameraHandler)
        } catch (t: Throwable) {
            fail("Falha ao iniciar captura raw: ${t.message ?: t.javaClass.simpleName}")
        }
    }

    /** Raw não tem keyframe. */
    override fun requestKeyframe() {
        // no-op
    }

    @Synchronized
    override fun stop() {
        if (!running && cameraDevice == null && session == null && reader == null) return
        running = false

        stopCamera()

        val currentReader = reader
        reader = null
        if (currentReader != null) {
            runCatching { currentReader.setOnImageAvailableListener(null, null) }
            runCatching { currentReader.close() }
        }

        val camThread = cameraThread
        cameraThread = null
        handler = null
        if (camThread != null) {
            if (camThread === Thread.currentThread()) {
                runCatching { camThread.quitSafely() }
            } else {
                try {
                    Handler(camThread.looper).postDelayed(
                        { runCatching { camThread.quitSafely() } },
                        5000L
                    )
                } catch (_: Exception) {
                    runCatching { camThread.quitSafely() }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Câmera
    // ------------------------------------------------------------------

    @SuppressLint("MissingPermission")
    private fun openCamera(cameraHandler: Handler) {
        val manager = context.getSystemService(Context.CAMERA_SERVICE) as CameraManager
        val chars = try {
            manager.getCameraCharacteristics(cameraId)
        } catch (e: Exception) {
            fail("Câmera indisponível: ${e.message ?: e.javaClass.simpleName}")
            return
        }
        configureRequestParameters(chars)

        try {
            manager.openCamera(cameraId, object : CameraDevice.StateCallback() {
                override fun onOpened(device: CameraDevice) {
                    attachCamera(device)
                }

                override fun onDisconnected(device: CameraDevice) {
                    runCatching { device.close() }
                    detachCamera(device)
                    fail("Câmera desconectada")
                }

                override fun onError(device: CameraDevice, error: Int) {
                    runCatching { device.close() }
                    detachCamera(device)
                    fail("Erro da câmera ($error)")
                }
            }, cameraHandler)
        } catch (e: SecurityException) {
            fail("Permissão de câmera negada")
        } catch (e: Exception) {
            fail("Falha ao abrir a câmera: ${e.message ?: e.javaClass.simpleName}")
        }
    }

    @Synchronized
    private fun attachCamera(device: CameraDevice) {
        if (!running || cameraDevice != null) {
            runCatching { device.close() }
            return
        }
        cameraDevice = device
        createSession(device)
    }

    @Synchronized
    private fun detachCamera(device: CameraDevice) {
        if (cameraDevice === device) cameraDevice = null
    }

    private fun configureRequestParameters(chars: CameraCharacteristics) {
        val ranges = try {
            chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
        } catch (_: Exception) {
            null
        }
        fpsRange = pickFpsRange(ranges)

        val afModes = try {
            chars.get(CameraCharacteristics.CONTROL_AF_AVAILABLE_MODES)
        } catch (_: Exception) {
            null
        }
        afMode = when {
            afModes == null ||
                afModes.contains(CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO) ->
                CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO
            afModes.contains(CaptureRequest.CONTROL_AF_MODE_AUTO) ->
                CaptureRequest.CONTROL_AF_MODE_AUTO
            else -> CaptureRequest.CONTROL_AF_MODE_OFF
        }

        val antibandingModes = try {
            chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_ANTIBANDING_MODES)
        } catch (_: Exception) {
            null
        }
        antibanding = if (antibandingModes == null ||
            antibandingModes.contains(CaptureRequest.CONTROL_AE_ANTIBANDING_MODE_AUTO)
        ) {
            CaptureRequest.CONTROL_AE_ANTIBANDING_MODE_AUTO
        } else {
            CaptureRequest.CONTROL_AE_ANTIBANDING_MODE_OFF
        }
    }

    private fun pickFpsRange(ranges: Array<Range<Int>>?): Range<Int> {
        if (ranges == null || ranges.isEmpty()) return Range(mode.fps, mode.fps)
        ranges.firstOrNull { it.lower == mode.fps && it.upper == mode.fps }?.let { return it }
        ranges.filter { it.upper == mode.fps }
            .maxByOrNull { it.lower }
            ?.let { return it }
        return ranges.maxByOrNull { it.upper } ?: Range(mode.fps, mode.fps)
    }

    private fun createSession(device: CameraDevice) {
        val surface = reader?.surface ?: run {
            fail("Surface do ImageReader indisponível")
            return
        }
        val cameraHandler = handler ?: Handler(Looper.getMainLooper())

        try {
            val builder = device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD)
            builder.addTarget(surface)
            builder.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO)
            builder.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, fpsRange)
            builder.set(CaptureRequest.CONTROL_AF_MODE, afMode)
            builder.set(
                CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE,
                CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE_OFF
            )
            builder.set(CaptureRequest.CONTROL_AE_ANTIBANDING_MODE, antibanding)
            val request = builder.build()

            @Suppress("DEPRECATION")
            device.createCaptureSession(listOf(surface), object :
                CameraCaptureSession.StateCallback() {
                override fun onConfigured(configured: CameraCaptureSession) {
                    applySession(configured, request, cameraHandler)
                }

                override fun onConfigureFailed(configured: CameraCaptureSession) {
                    fail("Falha ao configurar a sessão de captura raw")
                }
            }, cameraHandler)
        } catch (e: Exception) {
            fail("Sessão de câmera: ${e.message ?: e.javaClass.simpleName}")
        }
    }

    @Synchronized
    private fun applySession(
        configured: CameraCaptureSession,
        request: CaptureRequest,
        cameraHandler: Handler
    ) {
        if (!running) {
            runCatching { configured.close() }
            return
        }
        session = configured
        try {
            configured.setRepeatingRequest(request, null, cameraHandler)
        } catch (e: Exception) {
            fail("Falha ao iniciar captura: ${e.message ?: e.javaClass.simpleName}")
        }
    }

    private fun stopCamera() {
        val currentSession = session
        session = null
        if (currentSession != null) {
            runCatching { currentSession.stopRepeating() }
            runCatching { currentSession.close() }
        }
        val device = cameraDevice
        cameraDevice = null
        if (device != null) {
            runCatching { device.close() }
        }
    }

    // ------------------------------------------------------------------
    // Conversão NV12 e envio
    // ------------------------------------------------------------------

    private fun onImageAvailable(imageReader: ImageReader) {
        if (!running) return
        val image = try {
            imageReader.acquireLatestImage()
        } catch (_: Exception) {
            null
        } ?: return

        try {
            // Frames sem cliente são descartados pelo FrameSender; evita conversão inútil.
            if (!Status.clientConnected) return

            val nv12 = toNv12(image)
            sender.sendVideo(
                bytes = nv12,
                ptsUs = Clock.toElapsedUs(image.timestamp / 1000L),
                keyframe = false,
                format = Protocol.FORMAT_NV12
            )
        } catch (_: Throwable) {
            // Um frame com problema não derruba o stream.
        } finally {
            runCatching { image.close() }
        }
    }

    /** Converte YUV_420_888 em NV12 compacto (sem padding de linha). */
    private fun toNv12(image: Image): ByteArray {
        val w = image.width
        val h = image.height
        val out = ByteArray(w * h * 3 / 2)
        val planes = image.planes

        copyLuma(planes[0], w, h, out)

        val uPlane = planes[1]
        val vPlane = planes[2]
        val chromaWidth = w / 2
        val chromaHeight = h / 2
        val uvOffset = w * h

        val interleaved = uPlane.pixelStride == 2 && vPlane.pixelStride == 2 &&
            uPlane.rowStride == vPlane.rowStride && sharesBase(uPlane.buffer, vPlane.buffer)

        if (interleaved) {
            // NV12: a linha de U já contém U/V entrelaçados.
            val buffer = uPlane.buffer
            val src = buffer.duplicate()
            val base = src.position()
            for (row in 0 until chromaHeight) {
                val pos = base + row * uPlane.rowStride
                if (pos >= buffer.limit()) break
                src.position(pos)
                val count = minOf(w, src.remaining())
                if (count <= 0) break
                src.get(out, uvOffset + row * w, count)
            }
        } else {
            // Planos separados ou pixelStride 1: intercala manualmente.
            val rowU = ByteArray(chromaWidth)
            val rowV = ByteArray(chromaWidth)
            for (row in 0 until chromaHeight) {
                readRow(uPlane, row, chromaWidth, rowU)
                readRow(vPlane, row, chromaWidth, rowV)
                var dst = uvOffset + row * w
                for (col in 0 until chromaWidth) {
                    out[dst++] = rowU[col]
                    out[dst++] = rowV[col]
                }
            }
        }
        return out
    }

    private fun copyLuma(plane: Image.Plane, w: Int, h: Int, out: ByteArray) {
        val buffer = plane.buffer
        val base = buffer.position()
        val rowStride = plane.rowStride

        if (plane.pixelStride == 1) {
            val src = buffer.duplicate()
            for (row in 0 until h) {
                val pos = base + row * rowStride
                if (pos >= buffer.limit()) break
                src.position(pos)
                val count = minOf(w, src.remaining())
                if (count <= 0) break
                src.get(out, row * w, count)
            }
            return
        }

        // Caso raro: Y com pixelStride > 1.
        for (row in 0 until h) {
            val pos = base + row * rowStride
            for (col in 0 until w) {
                val index = pos + col * plane.pixelStride
                if (index >= buffer.limit()) break
                out[row * w + col] = buffer.get(index)
            }
        }
    }

    /** Lê uma linha de croma como bytes consecutivos (pixelStride 1 ou 2). */
    private fun readRow(plane: Image.Plane, row: Int, count: Int, dst: ByteArray) {
        val buffer = plane.buffer
        val start = buffer.position() + row * plane.rowStride
        if (start < 0 || start >= buffer.limit()) {
            Arrays.fill(dst, 0, count, 0)
            return
        }

        if (plane.pixelStride == 1) {
            val src = buffer.duplicate()
            src.position(start)
            val available = minOf(count, src.remaining())
            if (available > 0) src.get(dst, 0, available)
            if (available < count) Arrays.fill(dst, available, count, 0)
            return
        }

        var i = 0
        while (i < count) {
            val index = start + i * plane.pixelStride
            if (index >= buffer.limit()) break
            dst[i] = buffer.get(index)
            i++
        }
        if (i < count) Arrays.fill(dst, i, count, 0)
    }

    /** U e V em buffers entrelaçados compartilham a mesma base de memória. */
    private fun sharesBase(a: ByteBuffer, b: ByteBuffer): Boolean {
        if (a === b) return true
        if (a.hasArray() && b.hasArray()) return a.array() === b.array()
        if (a.isDirect && b.isDirect) {
            // No NV12 entrelaçado o V começa 1 byte após o U.
            val delta = b.position() - a.position()
            return delta == 0 || delta == 1 || delta == -1
        }
        return false
    }

    // ------------------------------------------------------------------
    // Erros
    // ------------------------------------------------------------------

    private fun fail(message: String) {
        if (!running) return
        running = false
        Status.lastError = message
        mainHandler.post {
            stop()
            onError(message)
        }
    }
}
