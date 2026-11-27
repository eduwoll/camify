package com.camify.app

import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Constantes e serialização do protocolo Camify v1.
 * Header fixo de 32 bytes, little-endian.
 */
object Protocol {
    const val VERSION = 1
    const val PORT = 5000
    const val HEADER_SIZE = 32

    const val TYPE_TEXT = 1
    const val TYPE_VIDEO = 2
    const val TYPE_CODEC_CONFIG = 3
    const val TYPE_PING = 4
    const val TYPE_PONG = 5

    const val FORMAT_NONE = 0
    const val FORMAT_H264 = 1
    const val FORMAT_NV12 = 2
    const val FORMAT_HEVC = 3
    const val FORMAT_MPEG4 = 4

    const val FLAG_KEYFRAME = 0x01

    // Handshake textual
    const val HANDSHAKE_PREFIX = "CAMIFY"
    const val CMD_REQUEST_KEYFRAME = "request_keyframe"
    /** host -> device: encerra a transmissão (a GUI desktop parou). */
    const val CMD_STOP = "stop"
    /** device -> host: a transmissão foi encerrada (notificação, erro etc.). */
    const val CMD_STOPPED = "stopped"

    private val MAGIC = byteArrayOf(0x43, 0x41, 0x4D, 0x49) // "CAMI"

    /** Header decodificado, usado pela thread leitora. */
    data class Header(
        val type: Int,
        val format: Int,
        val flags: Int,
        val frameId: Long,
        val ptsUs: Long,
        val width: Int,
        val height: Int,
        val payloadSize: Int,
        val reserved: Int
    )

    fun isMagic(bytes: ByteArray, offset: Int = 0): Boolean {
        if (bytes.size < offset + MAGIC.size) return false
        for (i in MAGIC.indices) {
            if (bytes[offset + i] != MAGIC[i]) return false
        }
        return true
    }

    /** Monta o header binário de 32 bytes. */
    fun header(
        type: Int,
        payloadSize: Int,
        format: Int = FORMAT_NONE,
        flags: Int = 0,
        frameId: Long = 0L,
        ptsUs: Long = 0L,
        width: Int = 0,
        height: Int = 0,
        reserved: Int = 0
    ): ByteArray {
        require(payloadSize >= 0) { "payloadSize negativo" }
        val bb = ByteBuffer.allocate(HEADER_SIZE).order(ByteOrder.LITTLE_ENDIAN)
        bb.put(MAGIC)
        bb.put(VERSION.toByte())
        bb.put(type.toByte())
        bb.put(format.toByte())
        bb.put(flags.toByte())
        bb.putInt((frameId and 0xFFFFFFFFL).toInt())
        bb.putLong(ptsUs)
        bb.putShort((width and 0xFFFF).toShort())
        bb.putShort((height and 0xFFFF).toShort())
        bb.putInt(payloadSize)
        bb.putInt(reserved)
        return bb.array()
    }

    /** Lê um header; retorna null se magic/versão inválidos. */
    fun parseHeader(bytes: ByteArray, offset: Int = 0): Header? {
        if (bytes.size - offset < HEADER_SIZE) return null
        if (!isMagic(bytes, offset)) return null

        val bb = ByteBuffer.wrap(bytes, offset, HEADER_SIZE).order(ByteOrder.LITTLE_ENDIAN)
        bb.position(offset + 4)
        val version = bb.get().toInt() and 0xFF
        if (version != VERSION) return null
        val type = bb.get().toInt() and 0xFF
        val format = bb.get().toInt() and 0xFF
        val flags = bb.get().toInt() and 0xFF
        val frameId = bb.getInt().toLong() and 0xFFFFFFFFL
        val ptsUs = bb.getLong()
        val width = bb.getShort().toInt() and 0xFFFF
        val height = bb.getShort().toInt() and 0xFFFF
        val payloadSize = bb.getInt()
        val reserved = bb.getInt()

        if (payloadSize < 0) return null
        return Header(type, format, flags, frameId, ptsUs, width, height, payloadSize, reserved)
    }

    fun isKeyframe(flags: Int): Boolean = flags and FLAG_KEYFRAME != 0

    /** Token de modo: "WxH@FPS:BITRATE:CODEC" (h264/hevc/mpeg4/raw). */
    fun modeToken(width: Int, height: Int, fps: Int, bitrate: Int, codec: String): String =
        "${width}x${height}@$fps:$bitrate:$codec"

    /**
     * Monta o handshake de sondagem de capacidades (`probe`).
     *
     * O app conecta no host (`adb reverse`) apenas para enviar câmeras e
     * modos; nenhum frame é transmitido e a conexão é fechada logo após a
     * linha vazia. Cada câmera tem sua lista em `modes.<id>`; `modes` e
     * `camera` descrevem a câmera padrão.
     */
    fun probeHandshake(
        device: String,
        androidVersion: String,
        sdk: Int,
        defaultCameraId: String,
        facing: String,
        modes: List<String>,
        cameras: List<Pair<String, String>>,
        modesByCamera: List<Pair<String, List<String>>>
    ): ByteArray {
        fun clean(value: String): String =
            value.replace('\n', ' ').replace('\r', ' ').trim()

        val sb = StringBuilder()
        sb.append(HANDSHAKE_PREFIX).append(' ').append(VERSION).append('\n')
        sb.append("probe=1\n")
        sb.append("device=").append(clean(device)).append('\n')
        sb.append("android=").append(clean(androidVersion)).append('\n')
        sb.append("sdk=").append(sdk).append('\n')
        sb.append("camera=").append(clean(defaultCameraId)).append('\n')
        sb.append("facing=").append(clean(facing)).append('\n')
        sb.append("modes=").append(modes.joinToString(",") { clean(it) }).append('\n')
        sb.append("cameras=")
            .append(cameras.joinToString(",") { (id, label) ->
                "${clean(id)}:${clean(label)}"
            })
            .append('\n')
        for ((id, cameraModes) in modesByCamera) {
            sb.append("modes.").append(clean(id)).append('=')
                .append(cameraModes.joinToString(",") { clean(it) })
                .append('\n')
        }
        sb.append('\n')
        return sb.toString().toByteArray(Charsets.UTF_8)
    }

    /**
     * Monta o handshake textual (UTF-8), encerrado por uma linha vazia.
     */
    fun handshake(
        device: String,
        androidVersion: String,
        sdk: Int,
        cameraId: String,
        facing: String,
        width: Int,
        height: Int,
        fps: Int,
        bitrate: Int,
        codec: String,
        mode: String,
        modes: List<String>,
        cameras: List<Pair<String, String>>
    ): ByteArray {
        fun clean(value: String): String =
            value.replace('\n', ' ').replace('\r', ' ').trim()

        val sb = StringBuilder()
        sb.append(HANDSHAKE_PREFIX).append(' ').append(VERSION).append('\n')
        sb.append("device=").append(clean(device)).append('\n')
        sb.append("android=").append(clean(androidVersion)).append('\n')
        sb.append("sdk=").append(sdk).append('\n')
        sb.append("camera=").append(clean(cameraId)).append('\n')
        sb.append("facing=").append(clean(facing)).append('\n')
        sb.append("width=").append(width).append('\n')
        sb.append("height=").append(height).append('\n')
        sb.append("fps=").append(fps).append('\n')
        sb.append("bitrate=").append(bitrate).append('\n')
        sb.append("codec=").append(clean(codec)).append('\n')
        sb.append("mode=").append(clean(mode)).append('\n')
        sb.append("modes=").append(modes.joinToString(",") { clean(it) }).append('\n')
        sb.append("cameras=")
            .append(cameras.joinToString(",") { (id, label) ->
                "${clean(id)}:${clean(label)}"
            })
            .append('\n')
        sb.append('\n')
        return sb.toString().toByteArray(Charsets.UTF_8)
    }
}
