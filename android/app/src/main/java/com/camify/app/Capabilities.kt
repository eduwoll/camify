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

enum class Facing(val wire: String) {
    FRONT("front"),
    BACK("back"),
    EXTERNAL("external")
}

/** Modo de captura/codificação suportado. */
data class Mode(val w: Int, val h: Int, val fps: Int, val bitrate: Int) {
    /** Ex.: "1920x1080@30" */
    val label: String get() = "${w}x${h}@$fps"

    /** Ex.: "1920x1080@30:8000000" (usado no handshake). */
    val token: String get() = Protocol.modeToken(w, h, fps, bitrate)
}

data class CameraInfo(
    val id: String,
    val facing: Facing,
    val label: String,
    val modes: List<Mode>
)

/**
 * Enumera câmeras e modos reais cruzando Camera2 com as capacidades
 * dos encoders H.264 disponíveis.
 */
object Capabilities {
    private val CANDIDATES = listOf(
        Mode(1920, 1080, 30, 8_000_000),
        Mode(1280, 720, 30, 4_000_000),
        Mode(640, 480, 30, 2_000_000)
    )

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

            val sizes = try {
                outputSizes(chars)
            } catch (_: Exception) {
                emptySet()
            }

            val modes = selectModes(sizes, encoders)
            val label = when (facing) {
                Facing.FRONT -> "Frontal ($id)"
                Facing.BACK -> "Traseira ($id)"
                Facing.EXTERNAL -> "Externa ($id)"
            }

            result.add(CameraInfo(id, facing, label, modes))
        }

        return result
    }

    private fun outputSizes(chars: CameraCharacteristics): Set<Pair<Int, Int>> {
        val map = chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
            ?: return emptySet()
        val sizes = map.getOutputSizes(MediaCodec::class.java)
            ?: map.getOutputSizes(ImageFormat.PRIVATE)
            ?: return emptySet()
        return sizes.map { it.width to it.height }.toHashSet()
    }

    /**
     * Filtra os candidatos que a câmera expõe e que algum encoder H.264
     * aceita (tamanho + taxa de quadros). Se nada casar, cai para os
     * tamanhos expostos pela câmera para não deixar a UI vazia.
     */
    private fun selectModes(
        sizes: Set<Pair<Int, Int>>,
        encoders: List<AvcEncoder>
    ): List<Mode> {
        val strict = CANDIDATES.filter { mode ->
            (mode.w to mode.h) in sizes && encoders.any { supports(it, mode) }
        }
        if (strict.isNotEmpty()) return strict

        val sizeOnly = CANDIDATES.filter { (it.w to it.h) in sizes }
        if (sizeOnly.isNotEmpty()) return sizeOnly

        // Último recurso: mantém a câmera selecionável.
        return listOf(CANDIDATES.last())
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
