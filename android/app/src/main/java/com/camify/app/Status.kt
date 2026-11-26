package com.camify.app

/**
 * Estado compartilhado entre o serviço de stream e a UI.
 * A UI apenas faz polling destes campos.
 */
object Status {
    @Volatile var running: Boolean = false
    @Volatile var clientConnected: Boolean = false

    @Volatile var cameraId: String = ""
    @Volatile var cameraLabel: String = ""
    @Volatile var modeLabel: String = ""

    /** Id do modo ativo ("WxH@FPS:codec"), usado para troca em runtime. */
    @Volatile var modeId: String = ""

    @Volatile var fps: Int = 0
    @Volatile var kbps: Int = 0

    @Volatile var framesSent: Long = 0
    @Volatile var framesDropped: Long = 0
    @Volatile var bytesSent: Long = 0

    @Volatile var latencyMs: Int = -1
    /** Banda estimada do link em bytes/s (o host envia `link=...`). */
    @Volatile var linkBytesPerSec: Long = 25_000_000L
    @Volatile var lastError: String? = null

    fun reset() {
        running = false
        clientConnected = false
        cameraId = ""
        cameraLabel = ""
        modeLabel = ""
        modeId = ""
        fps = 0
        kbps = 0
        framesSent = 0
        framesDropped = 0
        bytesSent = 0
        latencyMs = -1
        linkBytesPerSec = 25_000_000L
        lastError = null
    }

    fun clearError() {
        lastError = null
    }
}
