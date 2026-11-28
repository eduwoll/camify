package com.camify.app

import android.content.Context
import android.graphics.ImageFormat
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.util.Log
import android.util.Range
import android.util.Size
import java.util.Locale
import kotlin.math.min

enum class Facing(val wire: String) {
    FRONT("front"),
    BACK("back"),
    EXTERNAL("external")
}

/** Codec de transporte do modo de captura. */
enum class Codec(
    /** CODEC no token do modo (h264/hevc/mpeg4/raw). */
    val wire: String,
    /** MIME do encoder MediaCodec (null = sem encoder, raw). */
    val mime: String?,
    /** Valor do campo `codec=` do handshake. */
    val handshake: String,
    /** Nome para a UI. */
    val display: String
) {
    H264("h264", MediaFormat.MIMETYPE_VIDEO_AVC, "avc", "H.264"),
    HEVC("hevc", MediaFormat.MIMETYPE_VIDEO_HEVC, "hevc", "HEVC"),
    MPEG4("mpeg4", MediaFormat.MIMETYPE_VIDEO_MPEG4, "mpeg4", "MPEG-4"),
    RAW("raw", null, "raw", "RAW");

    /** Campo `format` do header binário do protocolo. */
    val format: Int
        get() = when (this) {
            H264 -> Protocol.FORMAT_H264
            HEVC -> Protocol.FORMAT_HEVC
            MPEG4 -> Protocol.FORMAT_MPEG4
            RAW -> Protocol.FORMAT_NV12
        }
}

/** Modo de captura/codificação suportado. */
data class Mode(
    val w: Int,
    val h: Int,
    val fps: Int,
    val bitrate: Int,
    val codec: Codec,
    /** Encoder MediaCodec específico (null = automático). */
    val encoderName: String? = null,
    /** Tag curta do encoder: "qcom-hw", "aosp-sw", etc. */
    val encoderTag: String? = null,
    /** Sessão constrained high-speed (o Camera2 limita exposição/3A). */
    val highSpeed: Boolean = false,
    /** Exposição manual opcional para reduzir a latência sensor→host. */
    val exposureTimeNs: Long? = null,
    val exposureIso: Int? = null
) {
    /** Identificador estável usado pelo extra `mode`. */
    val id: String
        get() = buildString {
            append("${w}x${h}@$fps:${codec.wire}")
            if (exposureTimeNs != null) {
                append("#ll${exposureTimeNs / 1_000_000L}ms")
            } else {
                encoderTag?.let { append("#$it") }
            }
        }

    /** Token do probe com a variante selecionável, quando houver. */
    val selectionToken: String
        get() = if (exposureTimeNs == null) token else "$token#ll${exposureTimeNs / 1_000_000L}ms"

    /** Label antigo, sem codec (compatibilidade com clis antigos). */
    val legacyLabel: String get() = "${w}x${h}@$fps"

    /** Ex.: "1920x1080@60 H.264 (16 Mbps)", "640x480@30 RAW (13.8 MB/s)". */
    val label: String
        get() = buildString {
            if (codec == Codec.RAW) {
                append("$legacyLabel ${codec.display} (${formatRate(bandwidthBytesPerSec)} MB/s)")
            } else {
                append("$legacyLabel ${codec.display} (${formatRate(bitrate.toLong())} Mbps)")
            }
            if (exposureTimeNs != null) {
                append(" · baixa latência (${exposureTimeNs / 1_000_000L} ms)")
            } else {
                encoderTag?.let { append(" · $it") }
            }
            if (highSpeed) append(" · high-speed")
        }

    /** Banda efetiva: vídeo = bitrate/8; raw = W*H*3/2*FPS. */
    val bandwidthBytesPerSec: Long
        get() = if (codec == Codec.RAW) {
            w.toLong() * h * 3 / 2 * fps
        } else {
            bitrate.toLong() / 8
        }

    /** Token do handshake: "WxH@FPS:BITRATE:CODEC". */
    val token: String get() = Protocol.modeToken(w, h, fps, bitrate, codec.wire)

    companion object {
        private fun formatRate(value: Long): String {
            val mb = value / 1_000_000.0
            return if (mb >= 100 || mb % 1.0 == 0.0) {
                String.format(Locale.US, "%.0f", mb)
            } else {
                String.format(Locale.US, "%.1f", mb)
            }
        }
    }
}

data class CameraInfo(
    val id: String,
    val facing: Facing,
    val label: String,
    val modes: List<Mode>
)

/**
 * Enumera câmeras e modos reais cruzando Camera2 com as capacidades
 * dos encoders H.264/HEVC/MPEG-4 e dos tamanhos YUV_420_888 (raw NV12).
 *
 * As taxas vêm do `StreamConfigurationMap` (`getOutputMinFrameDuration`) e de
 * `CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES`, então modos de 60 fps aparecem
 * apenas em aparelhos que realmente os expõem no caminho normal do Camera2.
 */
object Capabilities {
    private data class BaseMode(val w: Int, val h: Int, val bitrate30: Int)

    /** Bitrate de referência a 30 fps; escalado proporcionalmente por fps. */
    private val CODEC_BASES: List<Pair<Codec, List<BaseMode>>> = listOf(
        Codec.H264 to listOf(
            BaseMode(1920, 1080, 8_000_000),
            BaseMode(1280, 720, 4_000_000),
            BaseMode(640, 480, 2_000_000)
        ),
        Codec.HEVC to listOf(
            BaseMode(1920, 1080, 5_000_000),
            BaseMode(1280, 720, 2_500_000),
            BaseMode(640, 480, 1_500_000)
        ),
        Codec.MPEG4 to listOf(
            BaseMode(1920, 1080, 12_000_000),
            BaseMode(1280, 720, 6_000_000),
            BaseMode(640, 480, 3_000_000)
        )
    )

    /** Raw é liberado para toda resolução YUV até 1080p (limite de webcam). */
    private const val RAW_MAX_PIXELS = 1920 * 1080

    /**
     * High-speed constrained está implementado, mas o HAL deste S20 FE
     * entrega frames pretos no modo high-speed (ISP com `WB gain 0` e erros
     * de buffer), mesmo com exposição/ISO/ganhos manuais. Mantenha desligado
     * até validar em outro aparelho/firmware.
     */
    private const val HIGH_SPEED_ENABLED = false

    /** 60 primeiro; 30 como fallback. */
    private val FPS_CANDIDATES = listOf(60, 30)
    /** Raw em USB 2.0: 24 fps cabe em 720p (33 MB/s); 30 fps satura o link. */
    private val RAW_FPS_CANDIDATES = listOf(60, 30, 24)

    private data class Encoder(
        val name: String,
        val caps: MediaCodecInfo.VideoCapabilities,
        val hardware: Boolean,
        val tag: String
    )

    @Volatile private var encodersLogged = false

    private fun logEncodersOnce() {
        if (encodersLogged) return
        encodersLogged = true
        try {
            for (info in MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos) {
                if (!info.isEncoder) continue
                val hw = try {
                    info.isHardwareAccelerated
                } catch (_: Throwable) {
                    false
                }
                Log.d(
                    "Camify",
                    "encoder ${info.name} hw=$hw types=${info.supportedTypes.joinToString(",")}"
                )
            }
        } catch (_: Throwable) {
            // Sem lista de codecs.
        }
    }

    /**
     * Diagnóstico: o que o HAL anuncia no caminho constrained high-speed.
     * Útil quando nenhum modo high-speed aparece na lista.
     */
    private fun logHighSpeedCaps(cameraId: String, chars: CameraCharacteristics) {
        try {
            val map = streamMap(chars) ?: return
            val sizes = map.getHighSpeedVideoSizes()
            if (sizes.isEmpty()) {
                Log.d("Camify", "camera $cameraId sem high-speed")
                return
            }
            val detail = sizes.joinToString { size ->
                val ranges = try {
                    map.getHighSpeedVideoFpsRangesFor(size)
                        .joinToString(",") { "${it.lower}-${it.upper}" }
                } catch (_: Exception) {
                    "?"
                }
                "${size.width}x${size.height}[$ranges]"
            }
            Log.d("Camify", "camera $cameraId high-speed: $detail")
        } catch (_: Throwable) {
            // Câmera sem suporte a high-speed.
        }
    }

    fun enumerate(context: Context): List<CameraInfo> {
        logEncodersOnce()
        val manager = context.getSystemService(Context.CAMERA_SERVICE) as? CameraManager
            ?: return emptyList()
        val encodersByCodec = CODEC_BASES.associate { (codec, _) ->
            codec to loadEncoders(codec.mime)
        }
        val result = ArrayList<CameraInfo>()

        val ids = try {
            manager.cameraIdList
        } catch (_: Exception) {
            return emptyList()
        }

        for (id in ids) {
            val chars = try {
                manager.getCameraCharacteristics(id)
            } catch (_: Exception) {
                continue
            }

            val facing = when (chars.get(CameraCharacteristics.LENS_FACING)) {
                CameraCharacteristics.LENS_FACING_FRONT -> Facing.FRONT
                CameraCharacteristics.LENS_FACING_BACK -> Facing.BACK
                else -> Facing.EXTERNAL
            }

            val encoderSizes = try {
                encoderOutputSizes(chars)
            } catch (_: Exception) {
                emptySet()
            }
            val rawSizes = try {
                yuvOutputSizes(chars)
            } catch (_: Exception) {
                emptySet()
            }
            logHighSpeedCaps(id, chars)

            val modes = selectModes(chars, encoderSizes, rawSizes, encodersByCodec)
            val label = when (facing) {
                Facing.FRONT -> "Frontal ($id)"
                Facing.BACK -> "Traseira ($id)"
                Facing.EXTERNAL -> "Externa ($id)"
            }

            result.add(CameraInfo(id, facing, label, modes))
        }

        return result
    }

    /** Tamanhos aceitos pela cadeia de encode (Surface/MediaCodec). */
    private fun encoderOutputSizes(chars: CameraCharacteristics): Set<Pair<Int, Int>> {
        val sizes = streamMap(chars)?.getOutputSizes(MediaCodec::class.java)
            ?: streamMap(chars)?.getOutputSizes(ImageFormat.PRIVATE)
            ?: return emptySet()
        return sizes.map { it.width to it.height }.toHashSet()
    }

    /** Tamanhos disponíveis para ImageReader YUV_420_888 (modo raw). */
    private fun yuvOutputSizes(chars: CameraCharacteristics): Set<Pair<Int, Int>> {
        val sizes = streamMap(chars)?.getOutputSizes(ImageFormat.YUV_420_888) ?: return emptySet()
        return sizes.map { it.width to it.height }.toHashSet()
    }

    private fun streamMap(chars: CameraCharacteristics) =
        chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)

    /** Maior fps anunciado no AE (pode limitar o stream a 30 mesmo com sensor 60). */
    private fun aeMaxFps(chars: CameraCharacteristics): Int {
        val ranges = try {
            chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
        } catch (_: Exception) {
            null
        } ?: return 60
        return ranges.maxOfOrNull { it.upper } ?: 60
    }

    /** Fps máximo do caminho de encode para um tamanho. */
    private fun cameraMaxFps(
        chars: CameraCharacteristics,
        size: Size,
        format: Int? = null
    ): Double {
        val map = streamMap(chars) ?: return 0.0
        val durationNs = try {
            if (format != null) {
                map.getOutputMinFrameDuration(format, size)
            } else {
                val viaCodec = map.getOutputMinFrameDuration(MediaCodec::class.java, size)
                if (viaCodec > 0) viaCodec
                else map.getOutputMinFrameDuration(ImageFormat.PRIVATE, size)
            }
        } catch (_: Exception) {
            0L
        }
        return if (durationNs > 0) 1_000_000_000.0 / durationNs else 0.0
    }

    /**
     * Filtra os candidatos que a câmera expõe e que algum encoder do codec
     * aceita (tamanho + taxa de quadros). Raw exige o tamanho em
     * YUV_420_888. 60 fps entra quando câmera, AE e encoder permitem.
     */
    private fun selectModes(
        chars: CameraCharacteristics,
        encoderSizes: Set<Pair<Int, Int>>,
        rawSizes: Set<Pair<Int, Int>>,
        encodersByCodec: Map<Codec, List<Encoder>>
    ): List<Mode> {
        val modes = ArrayList<Mode>()
        val aeMax = aeMaxFps(chars)

        // Ordem fixa: H.264, HEVC, MPEG-4, RAW. Codecs sem encoder no
        // aparelho não entram na lista.
        for ((codec, bases) in CODEC_BASES) {
            val encoders = encodersByCodec[codec].orEmpty()
            if (encoders.isEmpty()) continue
            val built = buildVideoModes(chars, encoderSizes, encoders, codec, bases, aeMax)
            // Capabilities mentirosas/limitadas (ex.: MPEG-4 só até 176x144):
            // cai para o maior tamanho de câmera que o encoder aceita de fato.
            val group = if (built.isEmpty()) {
                fallbackVideoModes(chars, encoderSizes, encoders, codec, aeMax)
            } else {
                built
            }
            if (group.isEmpty()) logRejectedCodec(codec, encoders)
            val sorted = group.sortedWith(
                compareByDescending<Mode> { it.w * it.h }.thenByDescending { it.fps }
            )
            modes.addAll(sorted.distinctBy { it.id })
        }

        val rawCandidates = rawSizes
            .filter { (w, h) -> w >= 320 && h >= 240 && w * h <= RAW_MAX_PIXELS }
            .sortedWith(
                compareByDescending<Pair<Int, Int>> { it.first * it.second }
                    .thenByDescending { it.first }
            )
        val raw = ArrayList<Mode>()
        for ((w, h) in rawCandidates) {
            val size = Size(w, h)
            val cameraFps = cameraMaxFps(chars, size, ImageFormat.YUV_420_888)
            val maxFps = min(
                if (cameraFps > 0) cameraFps else aeMax.toDouble(),
                aeMax.toDouble()
            )
            for (fps in RAW_FPS_CANDIDATES) {
                if (fps > maxFps) continue
                raw.add(Mode(w, h, fps, rawBitrate(w, h, fps), Codec.RAW))
            }
        }
        raw.sortWith(compareByDescending<Mode> { it.w * it.h }.thenByDescending { it.fps })
        modes.addAll(raw)

        // High-speed fica por último para não virar o modo padrão da GUI.
        if (HIGH_SPEED_ENABLED) {
            val normalKeys = modes.map { "${it.w}x${it.h}@${it.fps}:${it.codec.wire}" }
                .toHashSet()
            val highSpeed = highSpeedModes(chars, encodersByCodec, normalKeys)
            if (highSpeed.isNotEmpty()) {
                Log.d("Camify", "high-speed: ${highSpeed.joinToString { it.label }}")
                modes.addAll(highSpeed)
            }
        }

        if (modes.isNotEmpty()) return modes

        // Último recurso: mantém a câmera selecionável.
        return listOf(Mode(640, 480, 30, 2_000_000, Codec.H264))
    }

    /** Modos de um codec com encoder, ordenados por inserção (hardware antes). */
    private fun buildVideoModes(
        chars: CameraCharacteristics,
        encoderSizes: Set<Pair<Int, Int>>,
        encoders: List<Encoder>,
        codec: Codec,
        bases: List<BaseMode>,
        aeMax: Int
    ): ArrayList<Mode> {
        val modes = ArrayList<Mode>()
        val manualExposure = supportsManualExposure(chars)

        for (base in bases) {
            if ((base.w to base.h) !in encoderSizes) continue
            val size = Size(base.w, base.h)
            val cameraFps = cameraMaxFps(chars, size)
            val maxFps = min(
                if (cameraFps > 0) cameraFps else aeMax.toDouble(),
                aeMax.toDouble()
            )
            for (fps in FPS_CANDIDATES) {
                if (fps > maxFps) continue
                val bitrate = base.bitrate30 * fps / 30
                for (encoder in encoders) {
                    val mode = Mode(
                        base.w, base.h, fps, bitrate, codec,
                        encoderName = encoder.name,
                        encoderTag = encoder.tag
                    )
                    if (supports(encoder, mode)) {
                        modes.add(mode)
                        if (codec == Codec.H264 && encoder.hardware && base.w == 1920 &&
                            fps == 30 && manualExposure
                        ) {
                            // Alternativas opt-in: a exposição curta reduz o
                            // atraso real, mas pode exigir mais luz/ISO.
                            modes.add(
                                mode.copy(
                                    encoderTag = "ll10ms",
                                    exposureTimeNs = 10_000_000L,
                                    exposureIso = 12_800
                                )
                            )
                            modes.add(
                                mode.copy(
                                    encoderTag = "ll5ms",
                                    exposureTimeNs = 5_000_000L,
                                    exposureIso = 32_000
                                )
                            )
                        }
                    }
                }
            }
        }
        return modes
    }

    /** Só anuncia `ll*` quando o request manual existe nesta câmera. */
    private fun supportsManualExposure(chars: CameraCharacteristics): Boolean {
        val aeModes = try {
            chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_MODES)
        } catch (_: Exception) {
            null
        } ?: return false
        if (!aeModes.contains(CaptureRequest.CONTROL_AE_MODE_OFF)) return false

        val requestKeys = try {
            chars.availableCaptureRequestKeys
        } catch (_: Exception) {
            return false
        }
        if (!requestKeys.contains(CaptureRequest.SENSOR_EXPOSURE_TIME) ||
            !requestKeys.contains(CaptureRequest.SENSOR_SENSITIVITY)
        ) {
            return false
        }

        val exposure = try {
            chars.get(CameraCharacteristics.SENSOR_INFO_EXPOSURE_TIME_RANGE)
        } catch (_: Exception) {
            null
        } ?: return false
        val iso = try {
            chars.get(CameraCharacteristics.SENSOR_INFO_SENSITIVITY_RANGE)
        } catch (_: Exception) {
            null
        } ?: return false
        return 5_000_000L in exposure.lower..exposure.upper &&
            10_000_000L in exposure.lower..exposure.upper && iso.lower < iso.upper
    }

    /** Banda bruta em bits/s, anunciada no handshake do modo raw. */
    private fun rawBitrate(w: Int, h: Int, fps: Int): Int = w * h * 3 / 2 * fps * 8

    /**
     * Fallback para encoders que anunciam menos que os tamanhos padrão
     * (ex.: MPEG-4 do A57 só até 176x144). Escolhe, por encoder, o maior
     * tamanho de câmera dentro do range anunciado, com o bitrate ~0,33 bpp.
     */
    private fun fallbackVideoModes(
        chars: CameraCharacteristics,
        encoderSizes: Set<Pair<Int, Int>>,
        encoders: List<Encoder>,
        codec: Codec,
        aeMax: Int
    ): List<Mode> {
        val modes = ArrayList<Mode>()
        for (encoder in encoders) {
            val maxW: Int
            val maxH: Int
            val fpsRange: android.util.Range<Int>
            try {
                maxW = encoder.caps.supportedWidths.upper
                maxH = encoder.caps.supportedHeights.upper
                fpsRange = encoder.caps.supportedFrameRates
            } catch (_: Throwable) {
                continue
            }
            val size = encoderSizes
                .filter { (w, h) ->
                    w >= 160 && h >= 120 && w <= maxW && h <= maxH && w * h <= RAW_MAX_PIXELS
                }
                .maxByOrNull { it.first.toLong() * it.second }
                ?: continue

            val cameraFps = cameraMaxFps(chars, Size(size.first, size.second))
            val maxFps = min(
                if (cameraFps > 0) cameraFps else aeMax.toDouble(),
                aeMax.toDouble()
            )
            for (fps in FPS_CANDIDATES) {
                if (fps > maxFps) continue
                if (fps < fpsRange.lower || fps > fpsRange.upper) continue
                val bitrate = (size.first.toLong() * size.second * fps / 3)
                    .toInt()
                    .coerceAtLeast(300_000)
                modes.add(
                    Mode(
                        size.first, size.second, fps, bitrate, codec,
                        encoderName = encoder.name,
                        encoderTag = encoder.tag
                    )
                )
            }
        }
        return modes
    }

    /** Diagnóstico: um codec com encoder mas nenhum modo aprovado pelo filtro. */
    private fun logRejectedCodec(codec: Codec, encoders: List<Encoder>) {
        val detail = encoders.joinToString { encoder ->
            try {
                val c = encoder.caps
                "${encoder.name}[w=${c.supportedWidths.lower}..${c.supportedWidths.upper} " +
                    "h=${c.supportedHeights.lower}..${c.supportedHeights.upper}]"
            } catch (_: Throwable) {
                encoder.name
            }
        }
        Log.d("Camify", "codec ${codec.wire} sem modos utilizáveis: $detail")
    }

    /**
     * Encoders de um MIME, hardware primeiro. Tags duplicadas (C2 + OMX)
     * continuam na lista: o tamanho decide qual serve, e o dedup por tag
     * acontece só nos modos aprovados.
     */
    private fun loadEncoders(mime: String?): List<Encoder> {
        if (mime == null) return emptyList()
        val result = ArrayList<Encoder>()
        try {
            for (info in MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos) {
                if (!info.isEncoder) continue
                if (info.supportedTypes.none { it.equals(mime, true) }) continue

                val caps = try {
                    info.getCapabilitiesForType(mime).videoCapabilities
                } catch (_: Exception) {
                    null
                } ?: continue

                val hardware = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    try {
                        info.isHardwareAccelerated
                    } catch (_: Throwable) {
                        false
                    }
                } else {
                    false
                }

                result.add(Encoder(info.name, caps, hardware, encoderTag(info.name, hardware)))
            }
        } catch (_: Exception) {
            // Sem lista de codecs; os fallbacks por tamanho ainda funcionam.
        }
        return result
            .sortedByDescending { it.hardware }
    }

    private fun encoderTag(name: String, hardware: Boolean): String {
        val n = name.lowercase()
        val vendor = when {
            "qcom" in n || "qti" in n -> "qcom"
            "exynos" in n -> "exynos"
            "samsung" in n -> "samsung"
            "android" in n || "google" in n || "aosp" in n -> "aosp"
            else -> n.substringAfterLast('.').take(12)
        }
        return "$vendor-${if (hardware) "hw" else "sw"}"
    }

    /**
     * Modos do caminho constrained high-speed. O Camera2 expõe tamanhos e
     * faixas de fps separados do caminho normal; o encoder precisa aceitar a
     * mesma combinação. Raw fica de fora (não cabe no USB 2.0).
     */
    private fun highSpeedModes(
        chars: CameraCharacteristics,
        encodersByCodec: Map<Codec, List<Encoder>>,
        normalKeys: Set<String>
    ): List<Mode> {
        val map = streamMap(chars) ?: return emptyList()
        val sizes = try {
            map.getHighSpeedVideoSizes()
        } catch (_: Exception) {
            return emptyList()
        }
        if (sizes.isEmpty()) return emptyList()

        val modes = ArrayList<Mode>()
        for (size in sizes) {
            if (size.width < 320 || size.height < 240) continue
            if (size.width.toLong() * size.height > RAW_MAX_PIXELS) continue
            val ranges = try {
                map.getHighSpeedVideoFpsRangesFor(size)
            } catch (_: Exception) {
                continue
            }
            for (range in ranges) {
                for (fps in highSpeedFps(range)) {
                    for ((codec, bases) in CODEC_BASES) {
                        if (codec == Codec.RAW) continue
                        val base = bases.firstOrNull {
                            it.w == size.width && it.h == size.height
                        } ?: continue
                        val key = "${size.width}x${size.height}@$fps:${codec.wire}"
                        if (key in normalKeys) continue
                        for (encoder in encodersByCodec[codec].orEmpty()) {
                            // A sessão constrained exige surface de encoder de
                            // hardware; encoder de software é recusado pelo HAL.
                            if (!encoder.hardware) continue
                            if (!supports(encoder, size.width, size.height, fps)) continue
                            modes.add(
                                Mode(
                                    size.width,
                                    size.height,
                                    fps,
                                    base.bitrate30 * fps / 30,
                                    codec,
                                    encoderName = encoder.name,
                                    encoderTag = encoder.tag,
                                    highSpeed = true
                                )
                            )
                        }
                    }
                }
            }
        }
        return modes
            .distinctBy { "${it.w}x${it.h}@${it.fps}:${it.codec.wire}" }
            .sortedWith(
                compareByDescending<Mode> { it.w * it.h }.thenByDescending { it.fps }
            )
    }

    /** Fps úteis de uma faixa high-speed (60, 120, 240). */
    private fun highSpeedFps(range: Range<Int>): List<Int> {
        val result = LinkedHashSet<Int>()
        for (fps in intArrayOf(range.upper, range.lower)) {
            if (fps in 60..240) result.add(fps)
        }
        // Faixas variáveis (ex.: 30-120) também permitem 60 fps.
        if (range.lower <= 60 && 60 <= range.upper) result.add(60)
        return result.toList()
    }

    private fun supports(encoder: Encoder, mode: Mode): Boolean =
        supports(encoder, mode.w, mode.h, mode.fps)

    private fun supports(encoder: Encoder, w: Int, h: Int, fps: Int): Boolean {
        val caps = encoder.caps
        return try {
            if (!caps.isSizeSupported(w, h)) return false
            val range = caps.getSupportedFrameRatesFor(w, h)
            fps.toDouble() >= range.lower && fps.toDouble() <= range.upper
        } catch (_: Exception) {
            false
        }
    }
}
