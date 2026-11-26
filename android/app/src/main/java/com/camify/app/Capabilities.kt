package com.camify.app

import android.content.Context
import android.graphics.ImageFormat
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import java.util.Locale

enum class Facing(val wire: String) {
    FRONT("front"),
    BACK("back"),
    EXTERNAL("external")
}

/** Codec de transporte do modo de captura. */
enum class Codec(val wire: String) {
    H264("h264"),
    RAW("raw")
}

/** Modo de captura/codificação suportado. */
data class Mode(
    val w: Int,
    val h: Int,
    val fps: Int,
    val bitrate: Int,
    val codec: Codec
) {
    /** Identificador estável usado pelo extra `mode`. Ex.: "640x480@30:raw". */
    val id: String get() = "${w}x${h}@$fps:${codec.wire}"

    /** Label antigo, sem codec (compatibilidade com autostart). */
    val legacyLabel: String get() = "${w}x${h}@$fps"

    /** Ex.: "1920x1080@30 H.264 (8 Mbps)", "640x480@30 raw (13.8 MB/s)". */
    val label: String
        get() = when (codec) {
            Codec.H264 -> "$legacyLabel H.264 (${formatRate(bitrate.toLong())} Mbps)"
            Codec.RAW -> "$legacyLabel raw (${formatRate(bandwidthBytesPerSec)} MB/s)"
        }

    /** Banda efetiva: H.264 = bitrate/8; raw = W*H*3/2*FPS. */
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
 * dos encoders H.264 e dos tamanhos YUV_420_888 (raw NV12).
 */
object Capabilities {
    private val H264_CANDIDATES = listOf(
        Mode(1920, 1080, 30, 8_000_000, Codec.H264),
        Mode(1280, 720, 30, 4_000_000, Codec.H264),
        Mode(640, 480, 30, 2_000_000, Codec.H264)
    )

    private val RAW_CANDIDATES = listOf(
        Mode(640, 480, 30, rawBitrate(640, 480, 30), Codec.RAW),
        Mode(960, 540, 30, rawBitrate(960, 540, 30), Codec.RAW)
    )

    /** Banda bruta em bits/s, anunciada no handshake do modo raw. */
    private fun rawBitrate(w: Int, h: Int, fps: Int): Int = w * h * 3 / 2 * fps * 8

    private data class AvcEncoder(
        val caps: MediaCodecInfo.VideoCapabilities,
        val hardware: Boolean
    )

    fun enumerate(context: Context): List<CameraInfo> {
        val manager = context.getSystemService(Context.CAMERA_SERVICE) as? CameraManager
            ?: return emptyList()
        val encoders = loadAvcEncoders()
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

            val modes = selectModes(encoderSizes, rawSizes, encoders)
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
        val map = chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
            ?: return emptySet()
        val sizes = map.getOutputSizes(MediaCodec::class.java)
            ?: map.getOutputSizes(ImageFormat.PRIVATE)
            ?: return emptySet()
        return sizes.map { it.width to it.height }.toHashSet()
    }

    /** Tamanhos disponíveis para ImageReader YUV_420_888 (modo raw). */
    private fun yuvOutputSizes(chars: CameraCharacteristics): Set<Pair<Int, Int>> {
        val map = chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
            ?: return emptySet()
        val sizes = map.getOutputSizes(ImageFormat.YUV_420_888) ?: return emptySet()
        return sizes.map { it.width to it.height }.toHashSet()
    }

    /**
     * Filtra os candidatos que a câmera expõe e que algum encoder H.264
     * aceita (tamanho + taxa de quadros). Raw exige o tamanho em
     * YUV_420_888. Se nada casar, mantém ao menos um modo para a UI.
     */
    private fun selectModes(
        encoderSizes: Set<Pair<Int, Int>>,
        rawSizes: Set<Pair<Int, Int>>,
        encoders: List<AvcEncoder>
    ): List<Mode> {
        val h264 = selectH264Modes(encoderSizes, encoders)
        val raw = RAW_CANDIDATES.filter { (it.w to it.h) in rawSizes }
        val modes = h264 + raw
        if (modes.isNotEmpty()) return modes

        // Último recurso: mantém a câmera selecionável.
        return listOf(H264_CANDIDATES.last())
    }

    private fun selectH264Modes(
        sizes: Set<Pair<Int, Int>>,
        encoders: List<AvcEncoder>
    ): List<Mode> {
        val strict = H264_CANDIDATES.filter { mode ->
            (mode.w to mode.h) in sizes && encoders.any { supports(it, mode) }
        }
        if (strict.isNotEmpty()) return strict

        return H264_CANDIDATES.filter { (it.w to it.h) in sizes }
    }

    private fun loadAvcEncoders(): List<AvcEncoder> {
        val result = ArrayList<AvcEncoder>()
        try {
            for (info in MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos) {
                if (!info.isEncoder) continue
                if (info.supportedTypes.none { it.equals(MediaFormat.MIMETYPE_VIDEO_AVC, true) }) continue

                val caps = try {
                    info.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC).videoCapabilities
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

                result.add(AvcEncoder(caps, hardware))
            }
        } catch (_: Exception) {
            // Sem lista de codecs; os fallbacks por tamanho ainda funcionam.
        }
        // Prefere encoders de hardware na validação.
        return result.sortedByDescending { it.hardware }
    }

    private fun supports(encoder: AvcEncoder, mode: Mode): Boolean {
        val caps = encoder.caps
        return try {
            if (!caps.isSizeSupported(mode.w, mode.h)) return false
            val range = caps.getSupportedFrameRatesFor(mode.w, mode.h)
            mode.fps.toDouble() >= range.lower && mode.fps.toDouble() <= range.upper
        } catch (_: Exception) {
            false
        }
    }
}
