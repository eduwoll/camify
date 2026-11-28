package com.camify.app

import android.annotation.SuppressLint
import android.content.Context
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraConstrainedHighSpeedCaptureSession
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.CaptureResult
import android.hardware.camera2.TotalCaptureResult
import android.hardware.camera2.params.RggbChannelVector
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.util.Range
import android.util.Size
import android.view.Surface
import kotlin.concurrent.thread

/**
 * Camera2 -> Surface de entrada do MediaCodec (H.264/HEVC/MPEG-4) -> FrameSender.
 */
class CameraStreamer(
    private val context: Context,
    private var cameraId: String,
    private val mode: Mode,
    private val sender: FrameSender,
    private val onError: (String) -> Unit
) : VideoSource {
    companion object {
        private const val DEQUEUE_TIMEOUT_US = 10_000L
    }

    private val mainHandler = Handler(Looper.getMainLooper())

    @Volatile private var running = false
    /** Invalida callbacks de uma câmera/sessão antiga durante a troca. */
    @Volatile private var cameraGen = 0
    @Volatile private var switchingKeyframe = false
    private var cameraThread: HandlerThread? = null
    private var handler: Handler? = null
    private var cameraDevice: CameraDevice? = null
    private var session: CameraCaptureSession? = null
    private var encoder: MediaCodec? = null
    private var inputSurface: Surface? = null
    private var drainThread: Thread? = null
    /** Ponte GL câmera high-speed -> surface do encoder. */
    private var glSink: GlEncoderSink? = null

    /**
     * Diagnóstico do high-speed: mostra a exposição/ISO que o HAL está
     * aplicando. A imagem preta costuma ser exposição 0 ou AE inativo.
     */
    private val highSpeedCallback = object : CameraCaptureSession.CaptureCallback() {
        private var frames = 0L

        override fun onCaptureCompleted(
            session: CameraCaptureSession,
            request: CaptureRequest,
            result: TotalCaptureResult
        ) {
            frames++
            if (frames % 60L != 1L) return
            Log.d(
                "Camify",
                "hs frame=$frames exp=${result.get(CaptureResult.SENSOR_EXPOSURE_TIME)}ns " +
                    "iso=${result.get(CaptureResult.SENSOR_SENSITIVITY)} " +
                    "ae=${result.get(CaptureResult.CONTROL_AE_STATE)} " +
                    "aeMode=${result.get(CaptureResult.CONTROL_AE_MODE)}"
            )
        }
    }

    /** Separa o atraso até o resultado do Camera2 do atraso adicional do encoder. */
    private val captureLatencyCallback = object : CameraCaptureSession.CaptureCallback() {
        override fun onCaptureStarted(
            session: CameraCaptureSession,
            request: CaptureRequest,
            timestamp: Long,
            frameNumber: Long
        ) {
            if (frameNumber % 30L != 1L) return
            val latMs = (Clock.elapsedUs() - Clock.toElapsedUs(timestamp / 1000L)) / 1000
            Log.d("Camify", "cap_start=${latMs}ms frame=$frameNumber")
        }

        override fun onCaptureCompleted(
            session: CameraCaptureSession,
            request: CaptureRequest,
            result: TotalCaptureResult
        ) {
            if (result.frameNumber % 30L != 1L) return
            val timestamp = result.get(CaptureResult.SENSOR_TIMESTAMP) ?: return
            val latMs = (Clock.elapsedUs() - Clock.toElapsedUs(timestamp / 1000L)) / 1000
            Log.d(
                "Camify",
                "cap_done=${latMs}ms frame=${result.frameNumber} " +
                    "exp=${result.get(CaptureResult.SENSOR_EXPOSURE_TIME)}ns " +
                    "iso=${result.get(CaptureResult.SENSOR_SENSITIVITY)}"
            )
        }
    }

    private var fpsRange: Range<Int> = Range(mode.fps, mode.fps)
    private var afMode: Int = CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO
    private var antibanding: Int = CaptureRequest.CONTROL_AE_ANTIBANDING_MODE_AUTO
    /** Exposição/ISO manuais do high-speed (o AE não roda nesse modo). */
    private var highSpeedExposureNs: Long = 0L
    private var highSpeedIso: Int = 0
    private var lowLatencyExposureNs: Long = 0L
    private var lowLatencyIso: Int = 0

    @Synchronized
    override fun start() {
        if (running) return
        running = true
        try {
            val codec = createEncoder()
            encoder = codec
            val surface = codec.createInputSurface()
            inputSurface = surface
            codec.start()
            startDrainThread()
            openCamera()
        } catch (t: Throwable) {
            fail("Falha ao iniciar câmera/encoder: ${t.message ?: t.javaClass.simpleName}")
        }
    }

    /** Pedido de keyframe (usado pelo handshake/PING do host). */
    override fun requestKeyframe() {
        if (!running) return
        val codec = encoder ?: return
        try {
            val params = Bundle()
            params.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
            codec.setParameters(params)
        } catch (_: Exception) {
            // Encoder pode estar reiniciando; ignora.
        }
    }

    @Synchronized
    override fun stop() {
        if (!running && cameraDevice == null && session == null &&
            encoder == null && inputSurface == null
        ) {
            return
        }
        running = false
        cameraGen++

        stopCamera()

        val drain = drainThread
        drainThread = null
        if (drain != null && drain !== Thread.currentThread()) {
            runCatching { drain.join(1000) }
        }

        releaseEncoder()

        val camThread = cameraThread
        cameraThread = null
        handler = null
        if (camThread != null) {
            if (camThread === Thread.currentThread()) {
                runCatching { camThread.quitSafely() }
            } else {
                // Espera callbacks pendentes de openCamera (que fecham o
                // device se o stream já parou) antes de encerrar o looper.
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
    // Encoder
    // ------------------------------------------------------------------

    private fun createEncoder(): MediaCodec {
        val name = selectEncoder()
        val mime = mode.codec.mime
            ?: throw IllegalStateException("Codec ${mode.codec.display} não usa encoder")
        var lastError: Exception? = null

        // Tenta com perfil/level e ajustes low-latency; se o encoder recusar,
        // degrada para uma configuração mínima. Perfil só existe no AVC.
        val attempts = if (mode.codec == Codec.H264 && !mode.highSpeed) {
            listOf(
                Triple(true, true, true),
                Triple(false, true, true),
                Triple(false, false, false)
            )
        } else {
            listOf(
                Triple(false, true, true),
                Triple(false, false, false)
            )
        }

        for ((withProfile, withTuning, withBitrateMode) in attempts) {
            val codec = try {
                if (name != null) {
                    MediaCodec.createByCodecName(name)
                } else {
                    MediaCodec.createEncoderByType(mime)
                }
            } catch (e: Exception) {
                lastError = e
                continue
            }

            try {
                val format = buildFormat(withProfile, withTuning, withBitrateMode)
                codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                return codec
            } catch (e: Exception) {
                lastError = e
                runCatching { codec.release() }
            }
        }

        throw lastError
            ?: IllegalStateException("Nenhum encoder ${mode.codec.display} disponível")
    }

    private fun selectEncoder(): String? {
        // Modo escolhido na UI já traz o encoder específico.
        mode.encoderName?.let { return it }
        val mime = mode.codec.mime ?: return null
        var fallback: String? = null
        try {
            for (info in MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos) {
                if (!info.isEncoder) continue
                if (info.supportedTypes.none { it.equals(mime, true) }) continue

                val caps = try {
                    info.getCapabilitiesForType(mime).videoCapabilities
                } catch (_: Exception) {
                    null
                } ?: continue

                val supported = try {
                    caps.isSizeSupported(mode.w, mode.h)
                } catch (_: Exception) {
                    false
                }
                if (!supported) continue

                val fpsSupported = try {
                    val range = caps.getSupportedFrameRatesFor(mode.w, mode.h)
                    mode.fps.toDouble() >= range.lower && mode.fps.toDouble() <= range.upper
                } catch (_: Exception) {
                    false
                }
                if (!fpsSupported) continue

                val hardware = try {
                    info.isHardwareAccelerated
                } catch (_: Throwable) {
                    false
                }
                if (hardware) return info.name
                if (fallback == null) fallback = info.name
            }
        } catch (_: Exception) {
            // Usa createEncoderByType como fallback.
        }
        return fallback
    }

    private fun buildFormat(
        withProfile: Boolean,
        withTuning: Boolean,
        withBitrateMode: Boolean
    ): MediaFormat {
        val format = MediaFormat.createVideoFormat(
            mode.codec.mime ?: MediaFormat.MIMETYPE_VIDEO_AVC, mode.w, mode.h
        )
        format.setInteger(
            MediaFormat.KEY_COLOR_FORMAT,
            MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface
        )
        format.setInteger(MediaFormat.KEY_BIT_RATE, mode.bitrate)
        format.setInteger(MediaFormat.KEY_FRAME_RATE, mode.fps)
        format.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)

        if (withBitrateMode) {
            format.setInteger(
                MediaFormat.KEY_BITRATE_MODE,
                MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR
            )
        }
        if (withTuning) {
            trySetInt(format, "latency", 1)
            trySetInt(format, "priority", 0)
            trySetInt(format, "operating-rate", mode.fps)
            // Sem B-frames para reduzir latência (chave não pública).
            trySetInt(format, "max-bframes", 0)
        }
        // Perfil/level explícitos só no AVC; HEVC/MPEG-4 omitem para
        // maximizar a compatibilidade entre encoders.
        if (withProfile && mode.codec == Codec.H264) {
            format.setInteger(
                MediaFormat.KEY_PROFILE,
                MediaCodecInfo.CodecProfileLevel.AVCProfileMain
            )
            format.setInteger(
                MediaFormat.KEY_LEVEL,
                MediaCodecInfo.CodecProfileLevel.AVCLevel41
            )
        }
        return format
    }

    private fun trySetInt(format: MediaFormat, key: String, value: Int) {
        try {
            format.setInteger(key, value)
        } catch (_: Exception) {
            // Chave opcional não suportada.
        }
    }

    private fun startDrainThread() {
        drainThread = thread(name = "camify-encoder", isDaemon = true) { drainLoop() }
    }

    private fun drainLoop() {
        val info = MediaCodec.BufferInfo()
        var csdSent = false
        var frameCount = 0L

        while (running) {
            val codec = encoder ?: break

            val index = try {
                codec.dequeueOutputBuffer(info, DEQUEUE_TIMEOUT_US)
            } catch (e: IllegalStateException) {
                if (running) fail("Encoder parou: ${e.message ?: "estado inválido"}")
                break
            } catch (e: Exception) {
                if (running) fail("Erro no encoder: ${e.message ?: e.javaClass.simpleName}")
                break
            }

            when {
                index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                    try {
                        Log.d(
                            "Camify",
                            "encoder=${codec.name} outLatency=" +
                                codec.outputFormat.getInteger("latency", -1)
                        )
                        val csd = extractCsd(codec.outputFormat)
                        if (csd != null) {
                            sender.sendCodecConfig(csd, mode.codec.format)
                            csdSent = true
                        }
                    } catch (_: Exception) {
                        // Mantém o stream mesmo sem CSD explícito.
                    }
                }

                index >= 0 -> {
                    var data: ByteArray? = null
                    var isKeyframe = false
                    var isCodecConfig = false
                    var ptsUs = 0L

                    try {
                        val buffer = codec.getOutputBuffer(index)
                        if (buffer != null && info.size > 0) {
                            buffer.position(info.offset)
                            buffer.limit(info.offset + info.size)
                            val bytes = ByteArray(info.size)
                            buffer.get(bytes)
                            data = bytes
                            isKeyframe = info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
                            isCodecConfig =
                                info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0
                            ptsUs = if (info.presentationTimeUs > 0) {
                                Clock.toElapsedUs(info.presentationTimeUs)
                            } else {
                                Clock.elapsedUs()
                            }
                        }
                    } catch (e: Exception) {
                        if (running) fail("Erro ao ler frame: ${e.message}")
                    } finally {
                        runCatching { codec.releaseOutputBuffer(index, false) }
                    }

                    val payload = data
                    if (payload != null && payload.isNotEmpty()) {
                        frameCount++
                        if (frameCount % 30L == 1L) {
                            val latMs = (Clock.elapsedUs() - ptsUs) / 1000
                            Log.d("Camify", "enc_lat=${latMs}ms key=$isKeyframe size=${payload.size}")
                        }
                        if (isCodecConfig) {
                            if (!csdSent) {
                                sender.sendCodecConfig(payload, mode.codec.format)
                                csdSent = true
                            }
                        } else {
                            sender.sendVideo(
                                payload, ptsUs, isKeyframe, format = mode.codec.format
                            )
                        }
                    }

                    if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0 && running) {
                        fail("Encoder finalizado inesperadamente")
                    }
                }
            }
        }
    }

    /** Concatena csd-0/1/2 (HEVC: VPS/SPS/PPS; MPEG-4: VOL). */
    private fun extractCsd(format: MediaFormat): ByteArray? {
        val parts = ArrayList<ByteArray>(3)
        for (key in arrayOf("csd-0", "csd-1", "csd-2")) {
            val buffer = try {
                format.getByteBuffer(key)
            } catch (_: Exception) {
                null
            } ?: continue

            val duplicate = buffer.duplicate()
            if (duplicate.remaining() <= 0) continue
            val bytes = ByteArray(duplicate.remaining())
            duplicate.get(bytes)
            parts.add(bytes)
        }
        if (parts.isEmpty()) return null

        val out = ByteArray(parts.sumOf { it.size })
        var offset = 0
        for (part in parts) {
            part.copyInto(out, offset)
            offset += part.size
        }
        return out
    }

    // ------------------------------------------------------------------
    // Câmera
    // ------------------------------------------------------------------

    @SuppressLint("MissingPermission")
    private fun openCamera() {
        val gen = ++cameraGen
        val manager = context.getSystemService(Context.CAMERA_SERVICE) as CameraManager
        val thread = HandlerThread("camify-camera").apply { start() }
        cameraThread = thread
        val cameraHandler = Handler(thread.looper)
        handler = cameraHandler

        val chars = manager.getCameraCharacteristics(cameraId)
        configureRequestParameters(chars)

        manager.openCamera(cameraId, object : CameraDevice.StateCallback() {
            override fun onOpened(device: CameraDevice) {
                if (gen != cameraGen || !running) {
                    runCatching { device.close() }
                    return
                }
                attachCamera(device)
            }

            override fun onDisconnected(device: CameraDevice) {
                runCatching { device.close() }
                if (gen != cameraGen) return
                detachCamera(device)
                fail("Câmera desconectada")
            }

            override fun onError(device: CameraDevice, error: Int) {
                runCatching { device.close() }
                if (gen != cameraGen) return
                detachCamera(device)
                fail("Erro da câmera ($error)")
            }
        }, cameraHandler)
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
        fpsRange = if (mode.highSpeed) {
            pickHighSpeedFpsRange(chars)
        } else {
            pickFpsRange(ranges)
        }
        val exposureRange = chars.get(CameraCharacteristics.SENSOR_INFO_EXPOSURE_TIME_RANGE)
        val isoRange = chars.get(CameraCharacteristics.SENSOR_INFO_SENSITIVITY_RANGE)
        lowLatencyExposureNs = mode.exposureTimeNs?.let { wanted ->
            exposureRange?.let { wanted.coerceIn(it.lower, it.upper) } ?: wanted
        } ?: 0L
        lowLatencyIso = mode.exposureIso?.let { wanted ->
            isoRange?.let { wanted.coerceIn(it.lower, it.upper) } ?: wanted
        } ?: 0
        if (lowLatencyExposureNs > 0) {
            Log.d("Camify", "low_latency exp=$lowLatencyExposureNs iso=$lowLatencyIso")
        }
        if (mode.highSpeed) {
            val exposure = exposureRange
            val iso = isoRange
            val aeModes = chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_MODES)
            val frameNs = 1_000_000_000L / mode.fps.coerceAtLeast(1)
            // O AE não roda no high-speed neste aparelho: sem exposição/ISO
            // manuais ele fica em 99.900 ns + ISO 50 (imagem preta). Metade do
            // período do frame evita motion blur sem escurecer demais.
            val wantedExposure = (frameNs / 2).coerceAtLeast(100_000L)
            highSpeedExposureNs = exposure?.let {
                wantedExposure.coerceIn(it.lower, it.upper)
            } ?: wantedExposure
            val wantedIso = 800
            highSpeedIso = iso?.let { wantedIso.coerceIn(it.lower, it.upper) } ?: wantedIso
            Log.d(
                "Camify",
                "hs caps fps=$fpsRange exp=$exposure iso=$iso " +
                    "ae=${aeModes?.joinToString(",")} -> " +
                    "manual exp=$highSpeedExposureNs iso=$highSpeedIso"
            )
        }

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

    /**
     * Faixa de fps de uma sessão constrained high-speed. As faixas ficam em
     * `getHighSpeedVideoFpsRangesFor`, que pode não aparecer em
     * `CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES`.
     */
    private fun pickHighSpeedFpsRange(chars: CameraCharacteristics): Range<Int> {
        val ranges = try {
            chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
                ?.getHighSpeedVideoFpsRangesFor(Size(mode.w, mode.h))
        } catch (_: Exception) {
            null
        }
        if (ranges.isNullOrEmpty()) return Range(mode.fps, mode.fps)
        ranges.firstOrNull { it.lower == mode.fps && it.upper == mode.fps }?.let { return it }
        ranges.firstOrNull { mode.fps in it.lower..it.upper }?.let { return it }
        return ranges.maxByOrNull { it.upper } ?: Range(mode.fps, mode.fps)
    }

    private fun createSession(device: CameraDevice) {
        val gen = cameraGen
        val surface = inputSurface ?: run {
            fail("Surface de entrada indisponível")
            return
        }
        val cameraHandler = handler ?: Handler(Looper.getMainLooper())

        // O HAL não entrega high-speed direto na surface do MediaCodec;
        // a câmera escreve numa SurfaceTexture e o GL desenha na surface do
        // encoder, preservando o timestamp.
        val gl = if (mode.highSpeed) {
            val sink = GlEncoderSink(mode.w, mode.h, surface)
            if (sink.start() == null) {
                sink.release()
                fail("Ponte GL high-speed indisponível")
                return
            }
            sink
        } else {
            null
        }
        glSink = gl

        try {
            val builder = device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD)
            if (gl != null) {
                // A câmera escreve só no preview; o GL alimenta o encoder.
                gl.previewSurface?.let { builder.addTarget(it) }
            } else {
                builder.addTarget(surface)
            }
            builder.set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO)
            builder.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, fpsRange)
            if (mode.highSpeed) {
                // Sem AE/AWB no high-speed: fixa exposição, ISO e ganhos de
                // branco. O AWB do HAL zera os ganhos nesse modo e a imagem
                // sai preta. AWB off + ganhos manuais evita isso.
                builder.set(
                    CaptureRequest.CONTROL_AE_MODE,
                    CaptureRequest.CONTROL_AE_MODE_OFF
                )
                builder.set(CaptureRequest.SENSOR_EXPOSURE_TIME, highSpeedExposureNs)
                builder.set(CaptureRequest.SENSOR_SENSITIVITY, highSpeedIso)
                builder.set(
                    CaptureRequest.SENSOR_FRAME_DURATION,
                    1_000_000_000L / mode.fps.coerceAtLeast(1)
                )
                builder.set(
                    CaptureRequest.CONTROL_AWB_MODE,
                    CaptureRequest.CONTROL_AWB_MODE_OFF
                )
                builder.set(
                    CaptureRequest.COLOR_CORRECTION_MODE,
                    CaptureRequest.COLOR_CORRECTION_MODE_FAST
                )
                builder.set(
                    CaptureRequest.COLOR_CORRECTION_GAINS,
                    RggbChannelVector(1.5f, 1.0f, 1.0f, 1.5f)
                )
            } else {
                builder.set(CaptureRequest.CONTROL_AF_MODE, afMode)
                builder.set(
                    CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE,
                    CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE_OFF
                )
                builder.set(CaptureRequest.CONTROL_AE_ANTIBANDING_MODE, antibanding)
                if (lowLatencyExposureNs > 0) {
                    builder.set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_OFF)
                    builder.set(CaptureRequest.SENSOR_EXPOSURE_TIME, lowLatencyExposureNs)
                    if (lowLatencyIso > 0) {
                        builder.set(CaptureRequest.SENSOR_SENSITIVITY, lowLatencyIso)
                    }
                }
            }
            val request = builder.build()

            if (mode.highSpeed) {
                createHighSpeedSession(
                    device,
                    listOfNotNull(gl?.previewSurface),
                    request,
                    cameraHandler
                )
            } else {
                @Suppress("DEPRECATION")
                device.createCaptureSession(listOf(surface), object :
                    CameraCaptureSession.StateCallback() {
                    override fun onConfigured(configured: CameraCaptureSession) {
                        if (gen != cameraGen || !running) {
                            runCatching { configured.close() }
                            return
                        }
                        applySession(configured, request, cameraHandler)
                    }

                    override fun onConfigureFailed(configured: CameraCaptureSession) {
                        if (gen != cameraGen) return
                        fail("Falha ao configurar a sessão de captura")
                    }
                }, cameraHandler)
            }
        } catch (e: Exception) {
            fail("Sessão de câmera: ${e.message ?: e.javaClass.simpleName}")
        }
    }

    /**
     * Cria a sessão constrained high-speed. O Camera2 exige uma requisição
     * cuja faixa de fps seja uma das anunciadas em
     * `getHighSpeedVideoFpsRangesFor`; a lista de requisições é gerada pelo
     * próprio sistema (`createHighSpeedRequestList`) e enviada com
     * `setRepeatingBurst`.
     */
    @Suppress("DEPRECATION")
    private fun createHighSpeedSession(
        device: CameraDevice,
        surfaces: List<Surface>,
        request: CaptureRequest,
        cameraHandler: Handler
    ) {
        val gen = cameraGen
        try {
            device.createConstrainedHighSpeedCaptureSession(
                surfaces,
                object : CameraCaptureSession.StateCallback() {
                    override fun onConfigured(configured: CameraCaptureSession) {
                        if (gen != cameraGen || !running) {
                            runCatching { configured.close() }
                            return
                        }
                        val highSpeed =
                            configured as? CameraConstrainedHighSpeedCaptureSession
                        if (highSpeed == null) {
                            runCatching { configured.close() }
                            fail("Sessão high-speed inválida para ${mode.w}x${mode.h}")
                            return
                        }
                        applyHighSpeedSession(highSpeed, request, cameraHandler)
                    }

                    override fun onConfigureFailed(configured: CameraCaptureSession) {
                        if (gen != cameraGen) return
                        fail(
                            "Falha ao configurar high-speed " +
                                "${mode.w}x${mode.h}@${mode.fps}: " +
                                "o HAL pode não aceitar encoder nesse modo"
                        )
                    }
                },
                cameraHandler
            )
        } catch (e: Exception) {
            fail("Sessão high-speed: ${e.message ?: e.javaClass.simpleName}")
        }
    }

    @Synchronized
    private fun applyHighSpeedSession(
        configured: CameraConstrainedHighSpeedCaptureSession,
        request: CaptureRequest,
        cameraHandler: Handler
    ) {
        if (!running) {
            runCatching { configured.close() }
            return
        }
        session = configured
        try {
            val requests = configured.createHighSpeedRequestList(request)
            configured.setRepeatingBurst(requests, highSpeedCallback, cameraHandler)
            if (switchingKeyframe) {
                switchingKeyframe = false
                requestKeyframe()
            }
        } catch (e: Exception) {
            fail("Falha ao iniciar captura high-speed: ${e.message ?: e.javaClass.simpleName}")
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
            configured.setRepeatingRequest(request, captureLatencyCallback, cameraHandler)
            if (switchingKeyframe) {
                switchingKeyframe = false
                requestKeyframe()
            }
        } catch (e: Exception) {
            fail("Falha ao iniciar captura: ${e.message ?: e.javaClass.simpleName}")
        }
    }

    // ------------------------------------------------------------------
    // Limpeza / erros
    // ------------------------------------------------------------------

    private fun fail(message: String) {
        if (!running) return
        Log.e("Camify", "falha: $message")
        running = false
        Status.lastError = message
        // Garante que a limpeza ocorra na thread principal, sem corrida com
        // o callback da câmera/encoder.
        mainHandler.post {
            stop()
            onError(message)
        }
    }

    /**
     * Troca a câmera mantendo o encoder, o drain thread e o socket.
     * Há uma pausa curta enquanto o Camera2 fecha/abre; um keyframe é pedido
     * ao final para o host retomar o decode sem reconectar.
     */
    fun switchCamera(newId: String) {
        if (!running || newId == cameraId) return
        Log.d("Camify", "switch_camera $cameraId -> $newId")

        cameraGen++ // invalida callbacks da câmera antiga
        stopCamera()
        cameraThread?.let { thread ->
            runCatching { thread.quitSafely() }
            runCatching { thread.join(500) }
        }
        cameraThread = null
        handler = null
        cameraId = newId
        switchingKeyframe = true

        thread(name = "camify-camera-switch", isDaemon = true) {
            try {
                Thread.sleep(300)
            } catch (_: InterruptedException) {
                return@thread
            }
            if (running) openCamera()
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
        val gl = glSink
        glSink = null
        if (gl != null) {
            runCatching { gl.release() }
        }
    }

    private fun releaseEncoder() {
        val codec = encoder
        encoder = null
        if (codec != null) {
            runCatching { codec.stop() }
        }
        inputSurface?.let { runCatching { it.release() } }
        inputSurface = null
        if (codec != null) {
            runCatching { codec.release() }
        }
    }
}
